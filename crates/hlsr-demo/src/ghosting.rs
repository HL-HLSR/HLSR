//! Адаптер рендера Ghosting Mod: Renewed (Source 2013, мод `ghostingmod`), `ghosting.js` 0.4.9 в
//! режиме мода `-ghrender` ([`crate::ghrender`]): игра на скрытом рабочем столе
//! ([`crate::render_host`]) одним запуском проигрывает плейлист игрока — весь или записи,
//! которые задевает интервал (`-ghrender_segments`); кадры `f_NNNN.tga` (появляются атомарно)
//! идут в FFmpeg (промежуточный H.264 без звука) и сразу удаляются, `audio.wav` — после `DONE`,
//! без сдвига; таймлайн и вырезанное — из журнала `ghrender.log`. Интервал и скорость режет
//! общий слой ([`crate::jobs`]).
//!
//! Строже 0.4.9 (решение владельца 5): старого пути (`+startdemos` пачками, сборки < 1.0.13)
//! нет — он не проверяет команды демки. Нужен Ghosting 1.0.13 или новее: без `-ghrender` в
//! `client.dll` — `GHRENDER_UNSUPPORTED`, мод не ответил журналом — тоже, без отката. Одиночная
//! демка и плейлист не из `demos/` мода — `RENDER_NOT_READY`, переименованная папка рана —
//! `PLAYLIST_PATH_ESCAPE`.
//!
//! Что адаптер возвращает игроку как было, — общее с HL1 ([`crate::game_render`]): реестр
//! `HKCU\Software\Valve\Source\ghostingmod\Settings`, mute `hl2.exe`, папка рендера в моде;
//! `cfg/config.cfg` и `console.log` игрока не трогаются: игра закрывается только заданием
//! помощника, журнал консоли (`+con_logfile`) — в папке задания.

use crate::errors::DemoError;
use crate::frame_pipe::FramePipe;
use crate::game_render::{self, Active, FPS, GameRender, Launch, Ports, Spec};
use crate::ghrender::{self, Fields, GameArgs, Line};
use crate::jobs::{Adapter, Material, RenderProgress, RenderRequest, SegmentProgress};
use crate::library::{Described, Segment};
use crate::planner::Source;
use crate::render_host::StartRequest;
use crate::source_render::{self, Picked, TgaInfo, command_line, plan_segments};
use hlsr_core::js::latin1_string;
use hlsr_core::js::math_round;
use hlsr_core::js::number::number_to_string;
use hlsr_core::json_text::js_number;
use hlsr_delivery::files_manifest::hash_file_sync;
use hlsr_delivery::paths::remove_within_zone;
use hlsr_delivery::ports::FreeSpace;
use serde_json::{Map, json};
use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::BuildHasher;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

pub const GAME_ID: &str = "ghosting-renewed";
pub const MOD: &str = "ghostingmod";
pub const EXE: &str = "hl2.exe";
pub const LINUX_EXE: &str = "hl2_linux";
pub const RENDER_DIR: &str = "hlsr-render";
pub const REGISTRY_KEY: &str = "HKCU\\Software\\Valve\\Source\\ghostingmod\\Settings";
pub const MARKER: &str = "ghosting-render.restore.json";
pub const REG_FILE: &str = "ghosting-render.settings.reg";
pub const UNMUTE_PENDING: &str = "ghostingUnmutePending";
/// Профиль оценки времени ([`crate::estimate::profile`]).
pub const PROFILE: &str = "ghosting-ghrender";
/// То же, когда мод отдаёт кадры в трубу ([`ghrender::Caps::pipe`]): рендер заметно быстрее.
pub const PIPE_PROFILE: &str = "ghosting-pipe";
/// Профиль оценки рендера несколькими копиями игры ([`copies_here`]).
pub const COPIES_PROFILE: &str = "ghosting-copies";
const STEAM_APP_ID: &str = "243730";

/// Что у Ghosting своё (`SPEC`). `integrity` — «GH DEMO DATA: INTACT» по выбору игрока;
/// `ownConfig`, `ownHud` — стандартный конфиг или HUD ([`source_render::config_arguments`]);
/// `music` — музыку игры можно убрать ([`config_for`]).
pub const SPEC: Spec = Spec {
    game_id: GAME_ID,
    image: EXE,
    registry_key: REGISTRY_KEY,
    marker: MARKER,
    reg_file: REG_FILE,
    unmute_pending: UNMUTE_PENDING,
    label: "Ghosting",
    other_running: None,
    required: &[EXE, MOD],
    render_root,
    caps: &[
        "keyhud",
        "audio",
        "integrity",
        "ownConfig",
        "ownHud",
        "music",
    ],
};

/// Спецификация нативной Linux-сборки Ghosting (`hl2_linux`, без реестра и mute Windows).
pub const LINUX_SPEC: Spec = Spec {
    game_id: GAME_ID,
    image: LINUX_EXE,
    registry_key: "",
    marker: MARKER,
    reg_file: REG_FILE,
    unmute_pending: UNMUTE_PENDING,
    label: "Ghosting",
    other_running: None,
    required: &[LINUX_EXE, MOD],
    render_root,
    caps: &[
        "keyhud",
        "audio",
        "integrity",
        "ownConfig",
        "ownHud",
        "music",
    ],
};

fn render_root(install: &Path) -> PathBuf {
    install.join(MOD).join(RENDER_DIR)
}

/// Первая строка журнала приходит через ~2,5 с после запуска игры; мод без режима молча висит
/// в меню.
const FIRST_LINE: Duration = Duration::from_secs(45);
/// Застой: дольше собственного таймаута мода на открытие демки (60 с, `FAIL DEMO_FAILED`).
const STALL: Duration = Duration::from_secs(75);
const MAX_JOURNAL_LINE: usize = 4096;
/// После `DONE` игра сама выходит через 1 с; дольше — закрывает задание.
const EXIT_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);
const RETRY: Duration = Duration::from_millis(25);
const REPORT: Duration = Duration::from_millis(200);
/// Оценка промежуточного H.264 (ultrafast, CRF 14) для проверки места.
const INTERMEDIATE_BITS_PER_PIXEL: f64 = 0.35;
const RESERVE_BYTES: f64 = 512.0 * 1024.0 * 1024.0;
const STDERR_TAIL: usize = 4000;

fn with_message(code: &str, message: impl Into<String>) -> DemoError {
    DemoError {
        message: message.into(),
        ..DemoError::new(code)
    }
}

fn frame_name(dir: &Path, index: u32) -> PathBuf {
    dir.join(format!("f_{index:04}.tga"))
}

/// Восемь случайных шестнадцатеричных знаков.
fn random_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{:08x}", RandomState::new().hash_one(nanos) as u32)
}

/// `jobId8(jobDir)`: папка задания в моде — первые 8 знаков id задания.
pub(crate) fn job_id8(job_dir: &Path) -> String {
    let name = job_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let id: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    if id.is_empty() { random_id() } else { id }
}

/// `resetArguments(logFile)`: сброс mute после закрытия заглушённой игры (помощник коротко
/// перезапустит её и снимет глушение); в самой игре звука нет.
fn reset_arguments(log_file: &str) -> Vec<String> {
    [
        "-steam",
        "-game",
        MOD,
        "-windowed",
        "-noborder",
        "-w",
        "640",
        "-h",
        "480",
        "-novid",
        "-multirun",
        "+con_logfile",
        log_file,
        "+developer",
        "1",
        "+volume",
        "0",
        "+snd_mute_losefocus",
        "0",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// `configFor(request, install, modJobDir)`: cfg стандартного конфига или HUD в папке задания в
/// моде (`std`), аргументы игры для них.
fn config_for(
    request: &RenderRequest,
    mod_job_dir: &Path,
    id8: &str,
) -> Result<Vec<String>, DemoError> {
    let dir = format!("{MOD}/{RENDER_DIR}/{id8}/std");
    let plan = source_render::config_arguments(request.own_config, request.own_hud, &dir);
    let std = mod_job_dir.join("std");
    for (name, text) in &plan.files {
        let file = name.split('/').fold(std.clone(), |p, part| p.join(part));
        let write = || -> io::Result<()> {
            fs::create_dir_all(file.parent().unwrap_or(&std))?;
            fs::write(&file, text)
        };
        write().map_err(|error| with_message("JOB_FAILED", error.to_string()))?;
    }
    let mut args = plan.args;
    if !request.music {
        // Команды `+` движок выполняет после конфигов игрока: громкость из них не вернётся.
        args.extend(["+snd_musicvolume".to_owned(), "0".to_owned()]);
    }
    Ok(args)
}

#[cfg(target_os = "linux")]
fn has_linux_opengl_lib(install: &Path) -> bool {
    let bin = install.join("bin");
    bin.join("opengl").join("libtogl.so").exists() || bin.join("libtogl_opengl.so").is_file()
}

#[cfg(not(target_os = "linux"))]
fn has_linux_opengl_lib(_install: &Path) -> bool {
    false
}

/// Окружение нативной Linux-сборки Ghosting (`hl2_linux`) для `-ghrender`: убирает `APPDIR`
/// (AppImage) и переменные лаунчера, настраивает `LD_LIBRARY_PATH`/DXVK/Steam (или OpenGL
/// при `use_opengl`) и глушит звук через `SDL_AUDIODRIVER=dummy` (в `audio.wav` движок пишет
/// напрямую, без вывода в систему).
fn linux_game_env(install: &Path, use_opengl: bool) -> Vec<(String, String)> {
    let mut map: std::collections::BTreeMap<String, String> =
        crate::render_host::child_env(std::env::vars())
            .into_iter()
            .collect();
    let appdir = map.get("APPDIR").filter(|dir| !dir.is_empty()).cloned();
    let filter_appdir = |raw: &str| -> String {
        let Some(appdir) = appdir.as_deref() else {
            return raw.to_owned();
        };
        raw.split(':')
            .filter(|part| !part.is_empty() && !part.starts_with(appdir))
            .collect::<Vec<_>>()
            .join(":")
    };
    if appdir.is_some()
        && let Some(path) = map.get("PATH").cloned()
    {
        map.insert("PATH".to_owned(), filter_appdir(&path));
    }
    let existing_ld = map
        .get("LD_LIBRARY_PATH")
        .map(|value| filter_appdir(value))
        .filter(|value| !value.is_empty());

    map.insert("LC_ALL".to_owned(), "en_US.UTF-8".to_owned());
    map.insert("LANG".to_owned(), "en_US.UTF-8".to_owned());
    let locale_dir = install.join("bin").join("locale");
    if locale_dir.exists() {
        map.insert(
            "LOCPATH".to_owned(),
            locale_dir.to_string_lossy().into_owned(),
        );
    }
    map.insert("SDL_VIDEODRIVER".to_owned(), "x11".to_owned());
    map.insert("SDL_AUDIODRIVER".to_owned(), "dummy".to_owned());
    map.insert("SteamAppId".to_owned(), STEAM_APP_ID.to_owned());
    map.insert("SteamGameId".to_owned(), STEAM_APP_ID.to_owned());

    let bin_dir = install.join("bin");
    let mut ld_parts = Vec::new();
    if use_opengl {
        #[cfg(unix)]
        {
            let opengl_dir = bin_dir.join("opengl");
            let opengl_lib = opengl_dir.join("libtogl.so");
            if !opengl_lib.exists() && bin_dir.join("libtogl_opengl.so").is_file() {
                let _ = fs::create_dir_all(&opengl_dir);
                let _ = std::os::unix::fs::symlink(Path::new("../libtogl_opengl.so"), &opengl_lib);
            }
        }
        ld_parts.push(bin_dir.join("opengl").to_string_lossy().into_owned());
    }
    ld_parts.push(bin_dir.to_string_lossy().into_owned());
    ld_parts.push(bin_dir.join("compat32").to_string_lossy().into_owned());
    if let Some(fallback_dir) = hlsr_delivery::linux_runtime::prepare_compat32_fallback(install) {
        ld_parts.push(fallback_dir.to_string_lossy().into_owned());
    }
    if let Some(existing) = existing_ld {
        ld_parts.push(existing);
    }
    map.insert("LD_LIBRARY_PATH".to_owned(), ld_parts.join(":"));

    if !use_opengl {
        if !map
            .get("DXVK_WSI_DRIVER")
            .is_some_and(|value| !value.is_empty())
        {
            map.insert("DXVK_WSI_DRIVER".to_owned(), "SDL2".to_owned());
        }
        if !map
            .get("DXVK_STATE_CACHE_PATH")
            .is_some_and(|value| !value.is_empty())
        {
            map.insert(
                "DXVK_STATE_CACHE_PATH".to_owned(),
                install.to_string_lossy().into_owned(),
            );
        }
        if !map
            .get("DXVK_LOG_PATH")
            .is_some_and(|value| !value.is_empty())
        {
            map.insert("DXVK_LOG_PATH".to_owned(), "none".to_owned());
        }
        let dxvk_conf = install.join("dxvk.conf");
        if dxvk_conf.exists()
            && !map
                .get("DXVK_CONFIG_FILE")
                .is_some_and(|value| !value.is_empty())
        {
            map.insert(
                "DXVK_CONFIG_FILE".to_owned(),
                dxvk_conf.to_string_lossy().into_owned(),
            );
        }
    }
    map.into_iter().collect()
}

/// `moveFile(from, to)`: игра и папка заданий бывают на разных дисках.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let mut source = fs::File::open(from)?;
    let mut target = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    io::copy(&mut source, &mut target)?;
    drop(source);
    let _ = fs::remove_file(from);
    Ok(())
}

/// `audio.wav` игры по её `DONE` из её папки `dir` — в `target`; `None` — звука нет или он не нужен.
fn take_audio(
    request: &RenderRequest,
    done: &Fields,
    dir: &Path,
    target: &Path,
) -> Result<Option<String>, DemoError> {
    let wav = dir.join("audio.wav");
    if !(request.audio && done.get("audio") == Some("audio.wav") && wav.exists()) {
        return Ok(None);
    }
    move_file(&wav, target).map_err(|error| with_message("JOB_FAILED", error.to_string()))?;
    Ok(Some(target.to_string_lossy().into_owned()))
}

/// Таймлайн и вырезанное по журналу (`SEGMENT`, `TIMER`) из `written` кадров — в `material`.
/// `segments` — записи всего задания (`-ghrender_segments`), `None` — весь ран.
fn material_of(
    request: &RenderRequest,
    picked: &[Picked],
    segments: Option<&str>,
    journal: &Journal,
    written: u32,
    material: Material,
) -> Result<Material, DemoError> {
    let mut t = 0.0;
    let starts: Vec<f64> = request
        .item
        .segments
        .iter()
        .map(|segment| {
            let start = t;
            t += segment.duration().filter(|d| *d > 0.0).unwrap_or(0.0);
            start
        })
        .collect();
    // Хвост после последнего кадра — до конца последней записи диапазона.
    let total = picked.last().map_or(0.0, |item| item.end);
    let timeline = ghrender::timeline_of(
        &journal.segments,
        &journal.timers,
        &journal.scales,
        f64::from(written),
        f64::from(request.fps),
        &starts,
        total,
    );
    // Без якорей SEGMENT материал диапазона считался бы с начала рана — клип не из того места.
    if let Some(segments) = segments
        && timeline.markers.is_empty()
    {
        return Err(with_message(
            "RENDER_FAILED",
            format!("В журнале -ghrender нет строк SEGMENT для записей {segments}"),
        ));
    }
    Ok(Material {
        offset: Some(timeline.offset),
        cuts: timeline.cuts,
        timeline: ghrender::with_range_start(timeline.markers, Some(request.range)),
        launches: Some(1.0),
        segments: Some(picked.len() as f64),
        frames: Some(f64::from(written)),
        ..material
    })
}

/// Остатки неудачного рендера копиями: части и списки в папке задания, папки копий в
/// моде. Не удалилось — уберёт конец задания.
fn remove_parts(job_dir: &Path, mod_job_dir: &Path, copies: usize) {
    for entry in fs::read_dir(job_dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("video") || name.starts_with("audio") || name.ends_with(".ffconcat") {
            let _ = fs::remove_file(entry.path());
        }
    }
    for k in 0..copies {
        let _ = remove_within_zone(mod_job_dir, &mod_job_dir.join(format!("p{k}")));
    }
}

/// Корень пути (`path.parse(path.resolve(p)).root`) без учёта регистра.
pub(crate) fn root_of(path: &Path) -> String {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    full.components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

// ---------------------------------------------------------------- FFmpeg

/// Промежуточный H.264 из кадров игры: FFmpeg читает кадры из stdin.
pub trait Encoder: Send {
    /// Ещё один кадр (пиксели TGA). Ошибка — `FFMPEG_FAILED`.
    fn write(&mut self, pixels: &[u8]) -> Result<(), DemoError>;
    /// Конец кадров: дождаться FFmpeg; код не 0 — `FFMPEG_FAILED` (`exitCode`).
    fn finish(self: Box<Self>) -> Result<(), DemoError>;
}

/// Запуск FFmpeg с аргументами (подмена в тестах).
pub type SpawnEncoder =
    dyn Fn(&Path, &[String]) -> Result<Box<dyn Encoder>, DemoError> + Send + Sync;

/// Свой процесс FFmpeg: гасится по своему дескриптору, если кадры не дописаны.
struct FfmpegPump {
    child: Child,
    stdin: Option<ChildStdin>,
    stderr: Option<JoinHandle<String>>,
}

/// Хвост `stderr.trim().slice(-500)`.
fn stderr_tail(text: &str) -> String {
    let text = text.trim();
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(500)).collect()
}

impl FfmpegPump {
    fn spawn(exe: &Path, args: &[String]) -> Result<Box<dyn Encoder>, DemoError> {
        let mut command = Command::new(exe);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command.spawn().map_err(|error| {
            let code = if error.kind() == io::ErrorKind::NotFound {
                "FFMPEG_MISSING"
            } else {
                "FFMPEG_START_FAILED"
            };
            with_message(code, error.to_string())
        })?;
        let mut stderr = child.stderr.take().expect("stderr в трубе");
        let reader = thread::spawn(move || {
            let mut text = String::new();
            let mut buffer = [0u8; 4096];
            while let Ok(read) = stderr.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if text.len() > STDERR_TAIL * 2 {
                    let cut = text.len() - STDERR_TAIL;
                    let at = (cut..text.len())
                        .find(|at| text.is_char_boundary(*at))
                        .unwrap_or(cut);
                    text.drain(..at);
                }
            }
            text
        });
        Ok(Box::new(FfmpegPump {
            stdin: child.stdin.take(),
            child,
            stderr: Some(reader),
        }))
    }

    fn stderr_text(&mut self) -> String {
        self.stderr
            .take()
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default()
    }
}

impl Encoder for FfmpegPump {
    fn write(&mut self, pixels: &[u8]) -> Result<(), DemoError> {
        let written = self
            .stdin
            .as_mut()
            .map_or(Err(io::ErrorKind::BrokenPipe.into()), |stdin| {
                stdin.write_all(pixels)
            });
        if written.is_ok() {
            return Ok(());
        }
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        Err(with_message(
            "FFMPEG_FAILED",
            stderr_tail(&self.stderr_text()),
        ))
    }

    fn finish(mut self: Box<Self>) -> Result<(), DemoError> {
        self.stdin = None;
        let status = self.child.wait();
        let stderr = self.stderr_text();
        let code = status.ok().and_then(|status| status.code());
        if code == Some(0) {
            return Ok(());
        }
        Err(DemoError {
            message: stderr_tail(&stderr),
            ..DemoError::new("FFMPEG_FAILED").with_details(json!({"exitCode": code}))
        })
    }
}

impl Drop for FfmpegPump {
    fn drop(&mut self) {
        if self.stdin.take().is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Кадры из трубы в FFmpeg своим потоком: чтение трубы ждёт игру, а цикл журнала ждать не
/// должен (отмена, застой, выход игры).
struct PipeReader {
    frames: Arc<AtomicU32>,
    thread: JoinHandle<(Box<dyn Encoder>, Result<(), DemoError>)>,
}

/// Насос кадров: FFmpeg запускается по первому кадру (его размер и формат) или по строке
/// `PIPE` журнала.
struct Pump<'a> {
    spawn: &'a SpawnEncoder,
    encoder: Option<Box<dyn Encoder>>,
    expected: (u32, u32),
    format: Option<(u16, u16, &'static str)>,
    written: u32,
    /// Труба кадров, пока игра её не открыла (до строки `PIPE`).
    pipe: Option<FramePipe>,
    /// Поток чтения трубы (после строки `PIPE`).
    reader: Option<PipeReader>,
    /// Кадры трубы кодирует сразу итоговый кодировщик ([`RenderRequest::direct`]) в `video.mp4`.
    direct: bool,
}

/// Видео насоса: промежуточное `video.mkv` или итоговое `video.mp4`. У Matroska метки времени в
/// миллисекундах — после переноса потока в MP4 средняя частота кадров уже не ровно 60/1.
fn pump_video(video: &Path, direct: bool) -> PathBuf {
    if direct {
        video.with_extension("mp4")
    } else {
        video.to_path_buf()
    }
}

impl Pump<'_> {
    /// `codec` — аргументы итогового кодировщика; нет — промежуточный H.264.
    fn start_args(info: &TgaInfo, fps: u32, video: &Path, codec: Option<&[String]>) -> Vec<String> {
        let mut args: Vec<String> = [
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            info.pix_fmt,
            "-s",
        ]
        .map(str::to_owned)
        .to_vec();
        args.push(format!("{}x{}", info.width, info.height));
        args.extend([
            "-framerate".into(),
            fps.to_string(),
            "-i".into(),
            "pipe:0".into(),
        ]);
        // TGA игры — снизу вверх.
        if !info.top_down {
            args.extend(["-vf".into(), "vflip".into()]);
        }
        let mut output = match codec {
            Some(codec) => codec.to_vec(),
            None => [
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "14",
                "-pix_fmt",
                "yuv420p",
            ]
            .map(str::to_owned)
            .to_vec(),
        };
        // NV12 мода — уже формат кодировщика (BT.709, 16..235): цвет FFmpeg не пересчитывает,
        // кодировщик берёт кадр как есть, а метки говорят плееру, как его показывать.
        if info.pix_fmt == "nv12" {
            let tags = [
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-color_range",
                "tv",
            ]
            .map(str::to_owned);
            let input = args.iter().position(|arg| arg == "-i").unwrap_or(0);
            args.splice(input..input, tags.iter().cloned());
            if let Some(at) = output.iter().position(|arg| arg == "-pix_fmt")
                && let Some(value) = output.get_mut(at + 1)
            {
                *value = "nv12".to_owned();
            }
            output.extend(tags);
        }
        args.extend(output);
        args.push("-y".to_owned());
        args.push(video.to_string_lossy().into_owned());
        args
    }

    /// Строка `PIPE` журнала (перед первым кадром): дальше в трубе кадры подряд, строки сверху
    /// вниз — BGRX (`bits=32`) или NV12 с видеокарты (`bits=12 format=nv12`). Размер сверяется,
    /// как у первого TGA; FFmpeg и поток чтения стартуют здесь.
    fn read_pipe(
        &mut self,
        pipe: FramePipe,
        layout: &Fields,
        fps: u32,
        video: &Path,
        ffmpeg: &Path,
        codec: Option<&[String]>,
    ) -> Result<(), DemoError> {
        let size = (layout.number("width"), layout.number("height"));
        if size != (f64::from(self.expected.0), f64::from(self.expected.1)) {
            return Err(DemoError {
                message: format!(
                    "Игра дала кадр {}x{}",
                    number_to_string(size.0),
                    number_to_string(size.1)
                ),
                ..DemoError::new("RESOLUTION_LIMITED")
                    .with_details(json!({"width": js_number(size.0), "height": js_number(size.1)}))
            });
        }
        let (Ok(width), Ok(height)) = (
            u16::try_from(self.expected.0),
            u16::try_from(self.expected.1),
        ) else {
            return Err(with_message("RENDER_FAILED", "Кадр больше 65535"));
        };
        let pixels = usize::from(width) * usize::from(height);
        let (bpp, pix_fmt, bytes) =
            match (layout.get("bits"), layout.get("format"), layout.get("rows")) {
                (Some("32"), None | Some("bgrx"), Some("topdown")) => (32, "bgr0", pixels * 4),
                (Some("12"), Some("nv12"), Some("topdown"))
                    if width % 2 == 0 && height % 2 == 0 =>
                {
                    (12, "nv12", pixels * 3 / 2)
                }
                _ => {
                    return Err(with_message(
                        "RENDER_FAILED",
                        "Незнакомый формат кадров трубы",
                    ));
                }
            };
        let info = TgaInfo {
            width,
            height,
            bpp,
            pix_fmt,
            top_down: true,
            offset: 0,
            bytes,
            complete: true,
        };
        let video = pump_video(video, codec.is_some());
        let mut encoder = (self.spawn)(ffmpeg, &Self::start_args(&info, fps, &video, codec))?;
        let mut file = pipe
            .into_reader()
            .map_err(|error| with_message("RENDER_FAILED", format!("Труба кадров: {error}")))?;
        let frames = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&frames);
        let thread = thread::spawn(move || {
            let mut frame = vec![0u8; info.bytes];
            let result = loop {
                match file.read_exact(&mut frame) {
                    Ok(()) => {}
                    // Игра закрыла трубу (вышла); хвост неполного кадра не нужен.
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break Ok(()),
                    Err(error) => {
                        break Err(with_message(
                            "RENDER_FAILED",
                            format!("Труба кадров: {error}"),
                        ));
                    }
                }
                if let Err(error) = encoder.write(&frame) {
                    break Err(error);
                }
                counter.fetch_add(1, Ordering::Relaxed);
            };
            // Труба закрывается здесь: игра, которая ещё пишет, получит ошибку записи и выйдет.
            (encoder, result)
        });
        self.direct = codec.is_some();
        self.format = Some((width, height, pix_fmt));
        self.reader = Some(PipeReader { frames, thread });
        Ok(())
    }

    /// Сколько кадров трубы уже в FFmpeg.
    fn sync_pipe(&mut self) {
        if let Some(reader) = &self.reader {
            self.written = reader.frames.load(Ordering::Relaxed);
        }
    }

    /// Конец чтения трубы: кодировщик возвращается насосу, ответ — чем кончил поток. Поток
    /// кончает, когда игра закрыла трубу (вышла) или кадр не принял FFmpeg. `wait` — сколько его
    /// ждать (труба ещё открыта или FFmpeg завис); не дождались — ошибка: поток остаётся сам по
    /// себе со своим FFmpeg, и ни повторять рендер, ни считать видео готовым нельзя.
    fn join_reader(&mut self, wait: Option<Duration>) -> Result<(), DemoError> {
        let Some(reader) = self.reader.take() else {
            return Ok(());
        };
        if let Some(wait) = wait {
            let until = Instant::now() + wait;
            while !reader.thread.is_finished() {
                if Instant::now() >= until {
                    return Err(with_message(
                        "RENDER_FAILED",
                        "Поток трубы кадров не закончил",
                    ));
                }
                thread::sleep(POLL);
            }
        }
        let joined = reader.thread.join();
        self.written = reader.frames.load(Ordering::Relaxed);
        match joined {
            Ok((encoder, result)) => {
                self.encoder = Some(encoder);
                result
            }
            Err(_) => Err(with_message("RENDER_FAILED", "Поток трубы кадров упал")),
        }
    }

    /// `pumpFrame`: кадр игры → FFmpeg. Окно больше рабочего стола игра обрезает (масштаб
    /// экрана, 4K на меньшем мониторе): растягивать молча не будем — понятная ошибка.
    fn frame(
        &mut self,
        buffer: &[u8],
        info: &TgaInfo,
        fps: u32,
        video: &Path,
        ffmpeg: &Path,
    ) -> Result<(), DemoError> {
        let size = (u32::from(info.width), u32::from(info.height));
        match self.format {
            None => {
                if size != self.expected {
                    return Err(DemoError {
                        message: format!("Игра дала кадр {}x{}", size.0, size.1),
                        ..DemoError::new("RESOLUTION_LIMITED")
                            .with_details(json!({"width": size.0, "height": size.1}))
                    });
                }
                self.encoder = Some((self.spawn)(
                    ffmpeg,
                    &Self::start_args(info, fps, video, None),
                )?);
                self.format = Some((info.width, info.height, info.pix_fmt));
            }
            Some((width, height, pix_fmt)) => {
                if (width, height, pix_fmt) != (info.width, info.height, info.pix_fmt) {
                    return Err(with_message(
                        "RENDER_FAILED",
                        format!(
                            "Кадр {}x{} вместо {width}x{height}",
                            info.width, info.height
                        ),
                    ));
                }
            }
        }
        let encoder = self.encoder.as_mut().expect("FFmpeg запущен");
        encoder.write(&buffer[info.offset..info.offset + info.bytes])?;
        self.written += 1;
        Ok(())
    }
}

// ---------------------------------------------------------------- журнал

/// Журнал `-ghrender`: первая строка, `DONE`, строки `SEGMENT`, `TIMER` и `SCALE`; `PIPE` — пока
/// её не забрал насос.
#[derive(Default)]
struct Journal {
    first: Option<String>,
    done: Option<Fields>,
    pipe: Option<Fields>,
    segments: Vec<Fields>,
    timers: Vec<Fields>,
    scales: Vec<Fields>,
}

/// Чтение `ghrender.log` с места, где остановились (строки — latin1).
struct LogReader {
    file: PathBuf,
    pos: u64,
    rest: Vec<u8>,
}

impl LogReader {
    /// Новые целые строки; `None` — файла нет или ничего не прибавилось.
    fn lines(&mut self) -> Option<Vec<Vec<u8>>> {
        let mut handle = fs::File::open(&self.file).ok()?;
        let size = handle.metadata().ok()?.len();
        if size <= self.pos {
            return None;
        }
        let mut chunk = vec![0u8; (size - self.pos).min(1024 * 1024) as usize];
        handle.seek(SeekFrom::Start(self.pos)).ok()?;
        let read = handle.read(&mut chunk).ok()?;
        self.pos += read as u64;
        self.rest.extend_from_slice(&chunk[..read]);
        let mut lines: Vec<Vec<u8>> = self
            .rest
            .split(|b| *b == b'\n')
            .map(<[u8]>::to_vec)
            .collect();
        self.rest = lines.pop().unwrap_or_default();
        // Строка без конца не копится: журнал короткими строками пишет мод, длинная — мусор.
        if self.rest.len() > MAX_JOURNAL_LINE {
            self.rest.clear();
        }
        Some(lines)
    }
}

/// Где цикл журнала одной игры ([`GhostingAdapter::watch_step`]).
struct Follow {
    log: LogReader,
    journal: Journal,
    failure: Option<DemoError>,
    /// Следующий кадр-файл.
    frame: u32,
    segment: Option<SegmentProgress>,
    last_activity: Instant,
}

impl Follow {
    fn new(watch: &Watch) -> Follow {
        Follow {
            log: LogReader {
                file: watch.mod_job_dir.join("ghrender.log"),
                pos: 0,
                rest: Vec::new(),
            },
            journal: Journal::default(),
            failure: None,
            frame: 0,
            segment: None,
            last_activity: watch.started,
        }
    }
}

/// Итог круга цикла журнала: игра всё отдала (`done`); `consumed` — следующий круг без паузы.
struct Step {
    done: bool,
    consumed: bool,
}

/// Прогресс рендера не чаще [`REPORT`]; `force` — всегда.
fn report(
    request: &RenderRequest,
    last: &mut Option<Instant>,
    force: bool,
    written: u32,
    frames_total: f64,
    segment: Option<SegmentProgress>,
) {
    let now = Instant::now();
    if !force && last.is_some_and(|at| now.duration_since(at) < REPORT) {
        return;
    }
    *last = Some(now);
    (request.on_progress)(&RenderProgress {
        fraction: (f64::from(written) / frames_total.max(1.0)).min(0.999),
        segment,
        message: None,
    });
}

// ---------------------------------------------------------------- копии

/// Наибольшее число копий: 4 копии почти не быстрее 3 (замер 1440p60, NVENC).
const MAX_COPIES: usize = 3;
/// Потоков процессора на копию игры.
const CPUS_PER_COPY: usize = 6;
/// Свободной памяти на копию игры.
const RAM_PER_COPY: u64 = 3 * 1024 * 1024 * 1024;
/// Видео на копию не короче двух минут: запуск игры стоит десятки секунд.
const SECONDS_PER_COPY: f64 = 120.0;

/// Сколько копий игры рендерят разом. `forced` ([`GhostingAdapter::with_copies`]) — без правил
/// железа и длины, не больше записей. Иначе нужен кодировщик видеокарты (`hw_encoder`: без него
/// промежуточное libx264 и так грузит процессор) и наименьшее из: 3, потоки/6, свободная память/3
/// ГиБ (не узнать — одна), видео по 2 минуты на копию, записи.
pub fn copies_for(
    forced: Option<usize>,
    hw_encoder: bool,
    cpus: usize,
    free_ram: Option<u64>,
    frames_total: f64,
    fps: f64,
    picked: usize,
) -> usize {
    if let Some(forced) = forced {
        return forced.min(picked).max(1);
    }
    if !hw_encoder {
        return 1;
    }
    let ram = free_ram.map_or(1, |bytes| (bytes / RAM_PER_COPY) as usize);
    let length = (frames_total / (fps * SECONDS_PER_COPY)).floor();
    let length = if length.is_finite() && length > 0.0 {
        length as usize
    } else {
        0
    };
    MAX_COPIES
        .min(cpus / CPUS_PER_COPY)
        .min(ram)
        .min(length)
        .min(picked)
        .max(1)
}

/// [`copies_for`] на этом компьютере: и рендер, и оценка его времени.
pub fn copies_here(
    forced: Option<usize>,
    hw_encoder: bool,
    frames_total: f64,
    fps: f64,
    picked: usize,
) -> usize {
    copies_for(
        forced,
        hw_encoder,
        thread::available_parallelism().map_or(1, NonZeroUsize::get),
        free_ram(),
        frames_total,
        fps,
        picked,
    )
}

/// Свободная физическая память, байт.
#[cfg(windows)]
fn free_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: структура своя, её размер — в `dwLength`.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys)
}

#[cfg(not(windows))]
fn free_ram() -> Option<u64> {
    None
}

/// Итоговый кодировщик — на видеокарте (NVENC, Quick Sync, AMF).
fn hw_encoder(codec: &[String]) -> bool {
    codec
        .iter()
        .any(|arg| ["_nvenc", "_qsv", "_amf"].iter().any(|hw| arg.contains(hw)))
}

/// Копия игры при рендере несколькими: свои записи, папка в моде, труба и видео.
struct Part<'a> {
    pump: Pump<'a>,
    follow: Follow,
    /// Папка копии в моде (`-ghrender_out`).
    dir: PathBuf,
    video: PathBuf,
    /// Записи копии в `picked`.
    span: std::ops::Range<usize>,
    frames: f64,
    started: Instant,
    done: bool,
}

/// Ждать, пока потоки чтения труб всех копий кончат (трубы закрываются с играми); `false` — не
/// дождались.
fn readers_done(parts: &[Part], wait: Duration) -> bool {
    let until = Instant::now() + wait;
    loop {
        let open = parts.iter().any(|part| {
            part.pump
                .reader
                .as_ref()
                .is_some_and(|reader| !reader.thread.is_finished())
        });
        if !open {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(POLL);
    }
}

// ---------------------------------------------------------------- адаптер

/// Профиль для оценки времени ([`crate::estimate::Input`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EstimateProfile {
    pub key: &'static str,
    pub launches: f64,
    pub segments: f64,
}

/// `GhostingAdapter`.
pub struct GhostingAdapter {
    game: GameRender,
    free_space: Arc<dyn FreeSpace>,
    spawn: Box<SpawnEncoder>,
    first_line: Duration,
    stall: Duration,
    /// Число копий игры вместо [`copies_for`] по железу ([`Self::with_copies`]).
    copies: Option<usize>,
}

/// Что видит цикл журнала.
struct Watch<'a> {
    mod_job_dir: &'a Path,
    video: &'a Path,
    frames_total: f64,
    count: usize,
    started: Instant,
}

impl GhostingAdapter {
    pub fn new(ports: Ports, free_space: Arc<dyn FreeSpace>) -> GhostingAdapter {
        let spec = if ports.windows { SPEC } else { LINUX_SPEC };
        GhostingAdapter {
            game: GameRender::new(spec, ports),
            free_space,
            spawn: Box::new(FfmpegPump::spawn),
            first_line: FIRST_LINE,
            stall: STALL,
            copies: None,
        }
    }

    fn supported_platform(&self) -> bool {
        self.game.windows() || cfg!(target_os = "linux")
    }

    /// Подмена FFmpeg (тесты).
    pub fn with_encoder(mut self, spawn: Box<SpawnEncoder>) -> GhostingAdapter {
        self.spawn = spawn;
        self
    }

    /// Подмена ожидания первой строки журнала и застоя (тесты).
    pub fn with_timeouts(mut self, first_line: Duration, stall: Duration) -> GhostingAdapter {
        self.first_line = first_line;
        self.stall = stall;
        self
    }

    /// Столько копий игры, сколько дадут Windows, труба кадров и записи, без правил железа и
    /// длины (тесты, живая проверка).
    pub fn with_copies(mut self, copies: usize) -> GhostingAdapter {
        self.copies = Some(copies);
        self
    }

    /// Общее рендера игр: восстановление после сбоя, сброс mute, возможности, выход лаунчера.
    pub fn game(&self) -> &GameRender {
        &self.game
    }

    /// `resetLaunch(install, active)`: беззвучный сброс mute без рендера; консоль — в своей папке
    /// в моде.
    pub fn reset_launch(install: &Path, active: &mut Active) -> Result<Launch, DemoError> {
        let id = random_id();
        active.mod_job_dir = Some(game_render::make_render_dir(&render_root(install), &id)?);
        let exe = install.join(EXE);
        let args = reset_arguments(&format!("{RENDER_DIR}/{id}/reset.log"));
        Ok(Launch {
            command_line: command_line(&exe.to_string_lossy(), &args),
            exe,
            cwd: install.to_path_buf(),
        })
    }

    /// `resetMute()`: mute после рендера снимается без экспорта. Ответ — снят.
    pub fn reset_mute(&self) -> bool {
        self.game.reset_mute(&Self::reset_launch)
    }

    /// Мод отдаёт кадры в трубу (`-ghrender_pipe`).
    fn pipe_supported(install: &Path) -> bool {
        ghrender::client_caps(&install.join(MOD)).is_ok_and(|caps| caps.pipe)
    }

    /// `estimateProfile(item, range, fps)`: один запуск игры; без `-ghrender` рендера нет.
    pub fn estimate_profile(
        &self,
        item: &Described,
        range: Option<source_render::Range>,
        fps: f64,
    ) -> EstimateProfile {
        let piped = self
            .game
            .install_path()
            .is_some_and(|install| Self::pipe_supported(&install));
        EstimateProfile {
            key: if piped { PIPE_PROFILE } else { PROFILE },
            launches: 1.0,
            segments: plan_segments(&item.segments, range, fps).picked.len() as f64,
        }
    }

    /// `canRender(item)`: `Err` — код отказа. Строже 0.4.9: без `-ghrender` не рендерим.
    pub fn can_render(&self, item: &Described) -> Result<(), DemoError> {
        if item.engine != Some("source") || item.game != Some("ghosting") {
            return Err(DemoError::new("DEMO_UNSUPPORTED"));
        }
        if !self.supported_platform() {
            return Err(DemoError::new("RENDER_NOT_READY"));
        }
        let install = self
            .game
            .install_path()
            .ok_or_else(|| DemoError::new("GAME_NOT_INSTALLED"))?;
        if !item.segments.iter().any(|segment| segment.ticks() > 1) {
            return Err(DemoError::new("DEMO_EMPTY"));
        }
        self.ghrender_playlist(&install, item, true).map(drop)
    }

    /// `ghrenderPlaylist(install, item, quiet)`: имя рана для `-ghrender` — `client.dll` мода
    /// знает режим и диапазон записей (протокол 2), ран — плейлист из `demos/` мода в своей
    /// папке. `quiet` — без записи в журнал (оценка и список зовут это при каждом выборе).
    pub fn ghrender_playlist(
        &self,
        install: &Path,
        item: &Described,
        quiet: bool,
    ) -> Result<String, DemoError> {
        let mod_dir = install.join(MOD);
        let refuse = |code: &str, why: &str| {
            if !quiet {
                self.game.logger().warn(&format!(
                    "[demo] Ghosting: {why} — экспорт только через -ghrender (Ghosting 1.0.13 или новее)"
                ));
            }
            Err(with_message(code, why))
        };
        let caps = match ghrender::client_caps(&mod_dir) {
            Ok(caps) => caps,
            Err(error) => {
                let code = hlsr_core::js::errno::code(&error).unwrap_or_default();
                return refuse(
                    "GHRENDER_UNSUPPORTED",
                    &format!("client.dll не читается: {code}"),
                );
            }
        };
        if !caps.ghrender || !caps.segments {
            let why = if caps.ghrender {
                "client.dll без -ghrender_segments (протокол 1)"
            } else {
                "client.dll не знает -ghrender"
            };
            return refuse("GHRENDER_UNSUPPORTED", why);
        }
        let file = match item.entry.files.first() {
            Some(file) if item.entry.kind == "playlist" => file,
            _ => return refuse("RENDER_NOT_READY", "это не плейлист рана"),
        };
        let Some(playlist) = ghrender::playlist_arg(&mod_dir, file) else {
            return refuse("RENDER_NOT_READY", "плейлист не из demos/ мода");
        };
        let entries = item.segments.iter().map(|segment: &Segment| {
            (
                segment.name.as_str(),
                segment.playlist.as_ref().map(|p| p.file.as_str()),
            )
        });
        if !ghrender::entries_in_place(&playlist, entries) {
            return refuse(
                "PLAYLIST_PATH_ESCAPE",
                "папку рана переименовали или скопировали (пути в плейлисте другие)",
            );
        }
        if !quiet {
            self.game
                .logger()
                .info(&format!("[demo] Ghosting: режим -ghrender, {playlist}"));
        }
        Ok(playlist)
    }

    /// `checkSegments(picked)`: плейлист хранит размер и SHA-256 каждого сегмента. Отмена — между
    /// сегментами: хэш всего плейлиста бывает долгим.
    fn check_segments(
        &self,
        picked: &[Picked],
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), DemoError> {
        for item in picked {
            if self.game.cancelled(cancel) {
                return Err(DemoError::new("CANCELLED"));
            }
            let segment = item.segment;
            let number = json!({"segment": item.index + 1});
            let is_file = fs::symlink_metadata(&segment.path).is_ok_and(|meta| meta.is_file());
            if !is_file {
                return Err(DemoError::new("SEGMENT_MISSING").with_details(number));
            }
            if let Some(playlist) = &segment.playlist {
                let changed = !playlist.size_matches
                    || (!playlist.sha256.is_empty()
                        && hash_file_sync(Path::new(&segment.path))
                            .map_err(|error| with_message("JOB_FAILED", error.message))?
                            != playlist.sha256);
                if changed {
                    return Err(DemoError::new("SEGMENT_CHANGED").with_details(number));
                }
            }
        }
        Ok(())
    }

    /// `checkSpace(...)`: кадры в моде (≤ 90 на диске) и два WAV на весь ран (`raw_` и
    /// `audio.wav`), промежуточное видео и звук в папке задания.
    fn check_space(
        &self,
        install: &Path,
        request: &RenderRequest,
        frames_total: f64,
    ) -> Result<(), DemoError> {
        let seconds = frames_total / f64::from(request.fps);
        let (width, height) = (f64::from(request.width), f64::from(request.height));
        let wav = (seconds * 176_400.0).ceil();
        let wav_bytes = if request.audio { wav } else { 0.0 };
        let video_bytes =
            (width * height * f64::from(request.fps) * INTERMEDIATE_BITS_PER_PIXEL * seconds / 8.0)
                .ceil();
        let game_need = width * height * 3.0 * 90.0 + wav * 2.0 + RESERVE_BYTES;
        let job_need = video_bytes * 2.0 + wav_bytes + RESERVE_BYTES;
        let free = |dir: &Path| self.free_space.free_bytes(dir).map(|bytes| bytes as f64);
        let (game_free, job_free) = (free(install), free(request.job_dir));
        let short = if root_of(install) == root_of(request.job_dir) {
            game_free.is_some_and(|free| free < game_need + job_need)
        } else {
            game_free.is_some_and(|free| free < game_need)
                || job_free.is_some_and(|free| free < job_need)
        };
        if short {
            return Err(DemoError::new("NO_SPACE"));
        }
        Ok(())
    }

    /// `renderJob(request, active)`.
    fn render_job(
        &self,
        request: &RenderRequest,
        active: &mut Active,
    ) -> Result<Material, DemoError> {
        if !self.supported_platform() {
            return Err(DemoError::new("RENDER_NOT_READY"));
        }
        let install = self
            .game
            .install_path()
            .ok_or_else(|| DemoError::new("GAME_NOT_INSTALLED"))?;
        let exe = install.join(self.game.spec.image);
        if !FPS.contains(&request.fps) {
            return Err(DemoError::new("COMBO_UNSUPPORTED"));
        }
        self.game.preflight(&exe)?;
        let playlist = self.ghrender_playlist(&install, request.item, false)?;
        let fps = f64::from(request.fps);
        let plan = plan_segments(&request.item.segments, Some(request.range), fps);
        if plan.picked.is_empty() {
            return Err(DemoError::new("DEMO_EMPTY"));
        }
        self.check_segments(&plan.picked, request.cancel)?;
        self.check_space(&install, request, plan.frames_total)?;
        if self.game.cancelled(request.cancel) {
            return Err(DemoError::new("CANCELLED"));
        }
        self.game.restore_previous()?;
        self.render_ghrender(
            request,
            active,
            &install,
            &exe,
            &playlist,
            &plan.picked,
            plan.frames_total,
        )
    }

    /// `renderGhrender(...)`: одним запуском — мод проигрывает плейлист игрока сам.
    #[allow(clippy::too_many_arguments)]
    fn render_ghrender(
        &self,
        request: &RenderRequest,
        active: &mut Active,
        install: &Path,
        exe: &Path,
        playlist: &str,
        picked: &[Picked],
        frames_total: f64,
    ) -> Result<Material, DemoError> {
        let (fps, width, height) = (request.fps, request.width, request.height);
        let id8 = job_id8(request.job_dir);
        let out = format!("{RENDER_DIR}/{id8}");
        let whole = plan_segments(&request.item.segments, None, f64::from(fps))
            .picked
            .len();
        let indexes: Vec<usize> = picked.iter().map(|item| item.index).collect();
        let segments = ghrender::segments_arg(&indexes, whole);
        let video = request.job_dir.join("video.mkv");
        let mut pump = Pump {
            spawn: &*self.spawn,
            encoder: None,
            expected: (width, height),
            format: None,
            written: 0,
            pipe: None,
            reader: None,
            direct: false,
        };

        self.game.snapshot(active, Map::new())?;
        let mod_job_dir = game_render::make_render_dir(&render_root(install), &id8)?;
        active.mod_job_dir = Some(mod_job_dir.clone());
        let config = config_for(request, &mod_job_dir, &id8)?;
        let exe_text = exe.to_string_lossy();
        let windows = self.game.windows();
        let reset_line = command_line(&exe_text, &reset_arguments(&format!("{out}/reset.log")));
        // `reset` — помощник сам снимает mute после игры (у копий — нет, см. `start_copy`).
        let make_start = |use_opengl: bool,
                          out: &str,
                          segments: Option<&str>,
                          pipe: Option<&str>,
                          unmute_all: bool,
                          reset: bool,
                          lead: bool|
         -> StartRequest {
            let args = ghrender::game_arguments(&GameArgs {
                width,
                height,
                fps,
                keyhud: request.keyhud,
                integrity: request.integrity,
                playlist,
                out,
                segments,
                lead,
                config: &config,
                pipe,
            });
            if windows {
                StartRequest {
                    exe: exe.to_path_buf(),
                    cwd: install.to_path_buf(),
                    command_line: command_line(&exe_text, &args),
                    args,
                    mute: true,
                    unmute_all,
                    reset_command_line: if reset {
                        reset_line.clone()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                }
            } else {
                StartRequest {
                    exe: exe.to_path_buf(),
                    cwd: install.to_path_buf(),
                    command_line: command_line(&exe_text, &args),
                    args,
                    virtual_screen: Some((width, height)),
                    mute: false,
                    unmute_all: false,
                    reset_command_line: String::new(),
                    env: Some(linux_game_env(install, use_opengl)),
                    ..Default::default()
                }
            }
        };
        // Кадры — в трубу, если мод её знает; не создалась или не заработала — файлами, как
        // раньше. Игра запускается заново не больше раза на причину: труба, OpenGL (Linux).
        let mut piped = Self::pipe_supported(install);
        // Несколько копий игры разом — только трубой в итоговый кодировщик (Windows) и с модом,
        // который умеет запись-разгон: иначе на стыках копий HUD играет стартовые анимации.
        let lead = ghrender::client_caps(&install.join(MOD)).is_ok_and(|caps| caps.lead);
        let copies = match request.direct {
            Some(codec) if windows && piped && lead => copies_here(
                self.copies,
                hw_encoder(codec),
                frames_total,
                f64::from(fps),
                picked.len(),
            ),
            _ => 1,
        };
        if copies > 1 {
            active.after_copies = Some(StartRequest {
                reset_only: true,
                exe: exe.to_path_buf(),
                cwd: install.to_path_buf(),
                command_line: reset_line.clone(),
                reset_exe: Some(exe.to_path_buf()),
                reset_command_line: reset_line.clone(),
                mute: false,
                ..StartRequest::default()
            });
            let start = |out: &str, segments: &str, pipe: &str, lead: bool| {
                make_start(false, out, Some(segments), Some(pipe), true, false, lead)
            };
            let mut parts = Vec::new();
            let error = match self.render_parallel(
                request,
                active,
                &mut parts,
                &mod_job_dir,
                picked,
                frames_total,
                copies,
                &start,
            ) {
                Ok(material) => return Ok(material),
                Err(error) => error,
            };
            let cancelled = self.game.cancelled(request.cancel) || error.code == "CANCELLED";
            self.game.stop_copies(active, false);
            // Игры закрыты — трубы тоже. Поток, который не кончил, остаётся со своим FFmpeg:
            // повторять нельзя (как у одной копии). Mute тогда снимет конец задания.
            if !readers_done(&parts, EXIT_WAIT) || cancelled {
                return Err(error);
            }
            drop(parts);
            self.game.logger().warn(&format!(
                "[demo] Ghosting -ghrender: параллельный рендер не удался ({}: {}) — повторяю одной копией",
                error.code, error.message
            ));
            // Mute копий снимет сброс одной копии: её заглушённые до неё сессии — свои.
            active.after_copies = None;
            remove_parts(request.job_dir, &mod_job_dir, copies);
        }
        let mut use_opengl = false;
        let (journal, started) = loop {
            if piped && pump.pipe.is_none() {
                match FramePipe::create(request.job_dir, &id8) {
                    Ok(pipe) => pump.pipe = Some(pipe),
                    Err(error) => {
                        self.game.logger().warn(&format!(
                            "[demo] Ghosting -ghrender: труба кадров не создана ({error}) — кадры файлами"
                        ));
                        piped = false;
                    }
                }
            }
            // Mute прошлой попытки — свой.
            let unmute_all = active.muted;
            let pipe = pump.pipe.as_ref().map(FramePipe::path);
            let with_pipe = pipe.is_some();
            let start = make_start(
                use_opengl,
                &out,
                segments.as_deref(),
                pipe,
                unmute_all,
                true,
                false,
            );
            let pid = self
                .game
                .start_host(active, &start, windows && unmute_all)?;
            // Таймауты — от запуска игры.
            let started = Instant::now();
            self.game.logger().info(&format!(
                "[demo] Ghosting -ghrender{}: PID {pid}, {width}x{height}@{fps}, записи {}{}",
                if use_opengl { " (OpenGL)" } else { "" },
                segments.as_deref().unwrap_or("все"),
                if with_pipe {
                    ", кадры в трубу"
                } else {
                    ""
                }
            ));
            let watch = Watch {
                mod_job_dir: &mod_job_dir,
                video: &video,
                frames_total,
                count: picked.len(),
                started,
            };
            let error = match self.watch_ghrender(request, active, &mut pump, &watch) {
                Ok(journal) => break (journal, started),
                Err(error) => error,
            };
            pump.sync_pipe();
            let blank = pump.written == 0;
            // Поток трубы уже кончил, а игра ещё жива: кадр не принял FFmpeg — причина у него.
            let cause = pump
                .reader
                .as_ref()
                .is_some_and(|reader| reader.thread.is_finished())
                .then(|| pump.join_reader(None).err())
                .flatten();
            // Linux: Vulkan (DXVK) не стартовал — игра вышла или молчит, журнала нет.
            let retry_opengl = !windows
                && !use_opengl
                && error.code == "GHRENDER_UNSUPPORTED"
                && blank
                && !mod_job_dir.join("ghrender.log").exists()
                && has_linux_opengl_lib(install);
            // Мод не открыл трубу или не смог в неё писать с первого кадра.
            let retry_files = with_pipe && error.code == "PIPE_FAILED" && blank && cause.is_none();
            let retry = retry_opengl || retry_files;
            // Игра закрывается раньше, чем ждать поток трубы: он читает, пока она открыта. Перед
            // новым запуском mute не сбрасывается: его снимет конец задания.
            self.game.stop_host(active, !retry);
            let late = pump.join_reader(Some(EXIT_WAIT)).err();
            if !retry || late.is_some() {
                // Игра жалуется на трубу и тогда, когда её бросил поток чтения: причина — у него.
                return Err(match cause.or(late) {
                    Some(cause) if error.code == "PIPE_FAILED" => cause,
                    None if error.code == "PIPE_FAILED" => {
                        with_message("RENDER_FAILED", error.message)
                    }
                    _ => error,
                });
            }
            if retry_files {
                self.game.logger().warn(&format!(
                    "[demo] Ghosting -ghrender: труба кадров не заработала ({}) — повторяю рендер файлами",
                    error.message
                ));
                piped = false;
                pump.pipe = None;
                // Журнал неудачной попытки: новая игра создаёт его не сразу, и лаунчер прочёл бы
                // в нём прежний отказ.
                match fs::remove_file(mod_job_dir.join("ghrender.log")) {
                    Err(cause) if cause.kind() != io::ErrorKind::NotFound => {
                        return Err(with_message("RENDER_FAILED", error.message));
                    }
                    _ => {}
                }
            } else {
                self.game.logger().warn(
                    "[demo] Ghosting -ghrender: Vulkan (DXVK) не стартовал — повторяю рендер через OpenGL",
                );
                use_opengl = true;
            }
            // Ни кадра не ушло: насос начинает заново (FFmpeg неудачной попытки гасится).
            pump.encoder = None;
            pump.format = None;
            pump.written = 0;
            pump.direct = false;
        };
        // Игра после DONE выходит сама; не вышла — её закроет задание. Mute снимает перезапуск.
        let until = Instant::now() + EXIT_WAIT;
        while active.exit_code().is_none() && !active.host_closed() && Instant::now() < until {
            self.game.poll(active);
            thread::sleep(Duration::from_millis(50));
        }
        self.game.stop_host(active, true);
        // Кадры шли трубой: игра закрыта — труба тоже, поток дочитывает последние кадры. Срок —
        // на случай, если трубу держит ещё кто-то или FFmpeg завис: иначе ждали бы вечно.
        let from_pipe = piped && pump.pipe.is_none();
        pump.join_reader(Some(STALL))?;
        let written = pump.written;
        let encoder = pump
            .encoder
            .take()
            .ok_or_else(|| with_message("RENDER_FAILED", "Игра не дала ни одного кадра"))?;
        encoder.finish()?;
        let done = journal.done.clone().unwrap_or_default();
        let field = |key: &str| done.get(key).unwrap_or("undefined").to_owned();
        let logger = self.game.logger();
        let audio = take_audio(
            request,
            &done,
            &mod_job_dir,
            &request.job_dir.join("audio.wav"),
        )?;
        if audio.is_none() && request.audio {
            logger.warn(&format!(
                "[demo] Ghosting -ghrender: звука нет (audio={}) — экспорт без звука",
                field("audio")
            ));
        }
        if done.number("frames") != f64::from(written) {
            logger.warn(&format!(
                "[demo] Ghosting -ghrender: кадров {written}, в журнале {}",
                field("frames")
            ));
        }
        logger.info(&format!(
            "[demo] Ghosting -ghrender: {written} кадров, сегментов {}, data={}, {} с",
            field("segments"),
            field("data"),
            number_to_string(math_round(started.elapsed().as_secs_f64()))
        ));
        material_of(
            request,
            picked,
            segments.as_deref(),
            &journal,
            written,
            Material {
                audio,
                profile: Some(if from_pipe { PIPE_PROFILE } else { PROFILE }.to_owned()),
                direct: pump.direct,
                ..Material::new(Source::Video(
                    pump_video(&video, pump.direct)
                        .to_string_lossy()
                        .into_owned(),
                ))
            },
        )
    }

    /// Рендер несколькими копиями игры разом: у каждой — свой кусок записей подряд, своя папка
    /// в моде (`p<k>`), труба и итоговое видео `video-<k>.mp4`; материал — списки concat частей
    /// `video.ffconcat` и `audio.ffconcat`. Ошибка — копии остаются в `active.copies`, а их трубы —
    /// в `parts`: закрывает и убирает их вызывающий.
    #[allow(clippy::too_many_arguments)]
    fn render_parallel<'a>(
        &'a self,
        request: &RenderRequest,
        active: &mut Active,
        parts: &mut Vec<Part<'a>>,
        mod_job_dir: &Path,
        picked: &[Picked],
        frames_total: f64,
        copies: usize,
        start: &dyn Fn(&str, &str, &str, bool) -> StartRequest,
    ) -> Result<Material, DemoError> {
        let (fps, width, height) = (request.fps, request.width, request.height);
        let id8 = job_id8(request.job_dir);
        let whole = plan_segments(&request.item.segments, None, f64::from(fps))
            .picked
            .len();
        let frames: Vec<f64> = picked.iter().map(|item| item.frames).collect();
        let job_failed = |error: io::Error| with_message("JOB_FAILED", error.to_string());
        let spans = ghrender::split_even(&frames, copies);
        let count = spans.len();
        for (k, span) in spans.into_iter().enumerate() {
            let dir = mod_job_dir.join(format!("p{k}"));
            fs::create_dir(&dir).map_err(job_failed)?;
            let indexes: Vec<usize> = picked[span.clone()].iter().map(|item| item.index).collect();
            // Копия не с начала сперва проигрывает запись перед своими, без кадров
            // (`-ghrender_lead`): к её первому кадру HUD такой же, как у одной копии на этом месте.
            let lead = span.start.checked_sub(1).map(|at| picked[at].index);
            let segments = match lead {
                Some(lead) => format!("{}-{}", lead + 1, indexes[indexes.len() - 1] + 1),
                None => ghrender::segments_arg(&indexes, whole)
                    .ok_or_else(|| with_message("RENDER_FAILED", "Копии достались все записи"))?,
            };
            let pipe = FramePipe::create(request.job_dir, &id8)
                .map_err(|error| with_message("RENDER_FAILED", format!("Труба кадров: {error}")))?;
            let launch = start(
                &format!("{RENDER_DIR}/{id8}/p{k}"),
                &segments,
                pipe.path(),
                lead.is_some(),
            );
            let pid = self.game.start_copy(active, &launch)?;
            // Таймауты — от запуска игры.
            let started = Instant::now();
            let video = request.job_dir.join(format!("video-{k}.mkv"));
            let part_frames = frames[span.clone()].iter().sum();
            let follow = Follow::new(&Watch {
                mod_job_dir: &dir,
                video: &video,
                frames_total: part_frames,
                count: span.len(),
                started,
            });
            self.game.logger().info(&format!(
                "[demo] Ghosting -ghrender, копия {}/{count}: PID {pid}, {width}x{height}@{fps}, записи {segments}{}, кадры в трубу",
                k + 1,
                if lead.is_some() {
                    " (первая — разгон, без кадров)"
                } else {
                    ""
                }
            ));
            parts.push(Part {
                pump: Pump {
                    spawn: &*self.spawn,
                    encoder: None,
                    expected: (width, height),
                    format: None,
                    written: 0,
                    pipe: Some(pipe),
                    reader: None,
                    direct: false,
                },
                follow,
                dir,
                video,
                span,
                frames: part_frames,
                started,
                done: false,
            });
        }
        let segment_of = |parts: &[Part]| {
            let seen: usize = parts.iter().map(|p| p.follow.journal.segments.len()).sum();
            (seen > 0).then(|| SegmentProgress {
                index: seen.min(picked.len()) as u32,
                count: picked.len() as u32,
            })
        };
        let written_of = |parts: &[Part]| parts.iter().map(|part| part.pump.written).sum::<u32>();
        let mut last_report: Option<Instant> = None;
        loop {
            if self.game.cancelled(request.cancel) {
                return Err(DemoError::new("CANCELLED"));
            }
            let mut consumed = false;
            // Копия, которая всё отдала, дальше не смотрится: её вышедшая игра — не ошибка.
            for (k, part) in parts.iter_mut().enumerate().filter(|(_, part)| !part.done) {
                let watch = Watch {
                    mod_job_dir: &part.dir,
                    video: &part.video,
                    frames_total: part.frames,
                    count: part.span.len(),
                    started: part.started,
                };
                let step = self.watch_step(
                    request,
                    active,
                    Some(k),
                    &mut part.pump,
                    &watch,
                    &mut part.follow,
                    &mut |_, _| {},
                )?;
                part.done = step.done;
                consumed |= step.consumed;
            }
            if parts.iter().all(|part| part.done) {
                break;
            }
            report(
                request,
                &mut last_report,
                false,
                written_of(parts),
                frames_total,
                segment_of(parts),
            );
            if !consumed {
                thread::sleep(POLL);
            }
        }
        report(
            request,
            &mut last_report,
            true,
            written_of(parts),
            frames_total,
            segment_of(parts),
        );
        // Игры после DONE выходят сами; не вышли — их закроют задания. Mute снимает один
        // беззвучный запуск после всех копий.
        let until = Instant::now() + EXIT_WAIT;
        let running = |active: &Active| {
            (0..parts.len()).any(|k| {
                active
                    .host_at(Some(k))
                    .is_some_and(|host| host.exit_code().is_none() && !host.closed())
            })
        };
        while running(active) && Instant::now() < until {
            for k in 0..parts.len() {
                self.game.poll_at(active, Some(k));
            }
            thread::sleep(Duration::from_millis(50));
        }
        self.game.stop_copies(active, true);
        // Срок — на случай, если трубу держит ещё кто-то или FFmpeg завис.
        if !readers_done(parts, STALL) {
            return Err(with_message(
                "RENDER_FAILED",
                "Поток трубы кадров не закончил",
            ));
        }
        // Копия, у которой NV12 с видеокарты не сошёлся, шлёт BGRX: у её части другие метки
        // цвета, а список без перекодирования берёт их у первой части.
        if parts
            .iter()
            .any(|part| part.pump.format != parts[0].pump.format)
        {
            return Err(with_message(
                "RENDER_FAILED",
                "Копии дали кадры в разном формате",
            ));
        }
        let logger = self.game.logger();
        let mut audio = Vec::new();
        for (k, part) in parts.iter_mut().enumerate() {
            part.pump.join_reader(None)?;
            let encoder = part
                .pump
                .encoder
                .take()
                .ok_or_else(|| with_message("RENDER_FAILED", "Игра не дала ни одного кадра"))?;
            encoder.finish()?;
            if !part.pump.direct {
                return Err(with_message(
                    "RENDER_FAILED",
                    format!("Копия {} дала кадры не трубой", k + 1),
                ));
            }
            let done = part.follow.journal.done.clone().unwrap_or_default();
            if done.number("frames") != f64::from(part.pump.written) {
                logger.warn(&format!(
                    "[demo] Ghosting -ghrender, копия {}: кадров {}, в журнале {}",
                    k + 1,
                    part.pump.written,
                    done.get("frames").unwrap_or("undefined")
                ));
            }
            let target = request.job_dir.join(format!("audio-{k}.wav"));
            audio.push((take_audio(request, &done, &part.dir, &target)?, done));
        }
        let with_audio = audio.iter().filter(|(file, _)| file.is_some()).count();
        if with_audio != 0 && with_audio != audio.len() {
            return Err(with_message("RENDER_FAILED", "Звук есть не у всех копий"));
        }
        let with_audio = with_audio != 0;
        if request.audio && !with_audio {
            logger.warn(&format!(
                "[demo] Ghosting -ghrender: звука нет (audio={}) — экспорт без звука",
                audio[0].1.get("audio").unwrap_or("undefined")
            ));
        }

        // Списки concat частей: итог читает их как одно видео и один звук, без склейки
        // ([`Material::listed`]).
        let fps_value = f64::from(fps);
        let header = "ffconcat version 1.0\n".to_owned();
        let (mut video_list, mut audio_list) = (header.clone(), header);
        let mut offsets = Vec::with_capacity(parts.len());
        let mut written = 0u32;
        for (k, part) in parts.iter().enumerate() {
            let duration = format!("duration {:.6}\n", f64::from(part.pump.written) / fps_value);
            video_list += &format!("file 'video-{k}.mp4'\n{duration}");
            audio_list += &format!("file 'audio-{k}.wav'\n{duration}");
            offsets.push(f64::from(written));
            written += part.pump.written;
        }
        let video_file = request.job_dir.join("video.ffconcat");
        let audio_file = request.job_dir.join("audio.ffconcat");
        let text = |path: &Path| path.to_string_lossy().into_owned();
        fs::write(&video_file, video_list).map_err(job_failed)?;
        if with_audio {
            fs::write(&audio_file, audio_list).map_err(job_failed)?;
        }
        let each: Vec<String> = parts
            .iter()
            .map(|part| part.pump.written.to_string())
            .collect();
        logger.info(&format!(
            "[demo] Ghosting -ghrender: {count} копии, {written} кадров ({}), {} с",
            each.join(" + "),
            number_to_string(math_round(parts[0].started.elapsed().as_secs_f64()))
        ));

        let segments: Vec<(&[Fields], f64)> = parts
            .iter()
            .zip(&offsets)
            .map(|(part, by)| (part.follow.journal.segments.as_slice(), *by))
            .collect();
        let journal = Journal {
            segments: ghrender::joined(&segments),
            timers: parts
                .iter()
                .zip(&offsets)
                .flat_map(|(part, by)| ghrender::shifted(&part.follow.journal.timers, *by))
                .collect(),
            scales: ghrender::joined_scales(
                &parts
                    .iter()
                    .zip(&offsets)
                    .map(|(part, by)| (part.follow.journal.scales.as_slice(), *by))
                    .collect::<Vec<_>>(),
            ),
            ..Journal::default()
        };
        let indexes: Vec<usize> = picked.iter().map(|item| item.index).collect();
        material_of(
            request,
            picked,
            ghrender::segments_arg(&indexes, whole).as_deref(),
            &journal,
            written,
            Material {
                audio: with_audio.then(|| text(&audio_file)),
                profile: Some(COPIES_PROFILE.to_owned()),
                direct: true,
                listed: true,
                ..Material::new(Source::Video(text(&video_file)))
            },
        )
    }

    /// `watchGhrender(...)`: журнал и кадры. Первая строка — [`ghrender::PROTOCOL`], конец —
    /// `DONE` и все его кадры; `FAIL` — код лаунчера.
    fn watch_ghrender(
        &self,
        request: &RenderRequest,
        active: &mut Active,
        pump: &mut Pump,
        watch: &Watch,
    ) -> Result<Journal, DemoError> {
        let mut follow = Follow::new(watch);
        let mut last_report: Option<Instant> = None;
        loop {
            if self.game.cancelled(request.cancel) {
                return Err(DemoError::new("CANCELLED"));
            }
            let step = self.watch_step(
                request,
                active,
                None,
                pump,
                watch,
                &mut follow,
                &mut |written, segment| {
                    report(
                        request,
                        &mut last_report,
                        false,
                        written,
                        watch.frames_total,
                        segment,
                    )
                },
            )?;
            if step.done {
                break;
            }
            if !step.consumed {
                thread::sleep(POLL);
            }
        }
        report(
            request,
            &mut last_report,
            true,
            pump.written,
            watch.frames_total,
            follow.segment,
        );
        Ok(follow.journal)
    }

    /// Новые строки журнала игры.
    fn read_log(&self, follow: &mut Follow, count: usize) {
        let Some(lines) = follow.log.lines() else {
            return;
        };
        follow.last_activity = Instant::now();
        for bytes in lines {
            let parsed = (bytes.len() <= MAX_JOURNAL_LINE)
                .then(|| ghrender::parse_line(&latin1_string(&bytes)))
                .flatten();
            let Some(line) = parsed else {
                continue;
            };
            self.journal_line(
                &line,
                &mut follow.journal,
                &mut follow.failure,
                &mut follow.segment,
                count,
            );
        }
    }

    /// Один круг цикла журнала игры помощника `slot` ([`GameRender::poll_at`]): журнал, кадры,
    /// конец, ошибки. `progress(кадров в FFmpeg, сегмент)` — когда кадров прибавилось.
    #[allow(clippy::too_many_arguments)]
    fn watch_step(
        &self,
        request: &RenderRequest,
        active: &mut Active,
        slot: Option<usize>,
        pump: &mut Pump,
        watch: &Watch,
        follow: &mut Follow,
        progress: &mut dyn FnMut(u32, Option<SegmentProgress>),
    ) -> Result<Step, DemoError> {
        let ffmpeg = &request.ffmpeg.ffmpeg;
        self.read_log(follow, watch.count);
        if let Some(error) = follow.failure.take() {
            return Err(error);
        }
        self.game.poll_at(active, slot);
        // Игра открыла трубу: дальше кадры идут через поток чтения.
        if let Some(layout) = follow.journal.pipe.take()
            && let Some(pipe) = pump.pipe.take()
        {
            pump.read_pipe(
                pipe,
                &layout,
                request.fps,
                watch.video,
                ffmpeg,
                request.direct,
            )?;
        }
        if let Some(finished) = pump.reader.as_ref().map(|r| r.thread.is_finished()) {
            let before = pump.written;
            if finished {
                // Труба закрыта (игра вышла) или кадр не принял FFmpeg.
                pump.join_reader(None)?;
            } else {
                pump.sync_pipe();
            }
            if pump.written != before {
                follow.last_activity = Instant::now();
                progress(pump.written, follow.segment);
            }
        }
        let mut consumed = false;
        while frame_name(watch.mod_job_dir, follow.frame).exists() {
            Self::consume_ready(
                pump,
                &frame_name(watch.mod_job_dir, follow.frame),
                request.fps,
                watch.video,
                ffmpeg,
            )?;
            follow.frame += 1;
            consumed = true;
            follow.last_activity = Instant::now();
            progress(pump.written, follow.segment);
            if self.game.cancelled(request.cancel) {
                return Err(DemoError::new("CANCELLED"));
            }
        }
        let now = Instant::now();
        let done = |consumed| {
            Ok(Step {
                done: true,
                consumed,
            })
        };
        if let Some(finished) = &follow.journal.done {
            // `!(frame < frames)`: и при frames=NaN. Кадры файлами — `written` и есть `frame`.
            if f64::from(pump.written).partial_cmp(&finished.number("frames"))
                != Some(std::cmp::Ordering::Less)
            {
                return done(consumed);
            }
            // Кадры появляются атомарно; DONE раньше последнего кадра — подождать недолго.
            if now.duration_since(follow.last_activity) > EXIT_WAIT {
                self.game.logger().warn(&format!(
                    "[demo] Ghosting -ghrender: DONE frames={}, а кадров {}",
                    finished.get("frames").unwrap_or("undefined"),
                    pump.written
                ));
                return done(consumed);
            }
        } else {
            if follow.journal.first.is_none() && now.duration_since(watch.started) > self.first_line
            {
                return Err(with_message(
                    "GHRENDER_UNSUPPORTED",
                    "Нет журнала ghrender.log",
                ));
            }
            if let Some(code) = active.host_at(slot).and_then(|host| host.exit_code()) {
                self.read_log(follow, watch.count);
                if let Some(error) = follow.failure.take() {
                    return Err(error);
                }
                // Вышла, не написав ни строки (у мода код 2: журнал не создать).
                if follow.journal.first.is_none() {
                    return Err(with_message(
                        "GHRENDER_UNSUPPORTED",
                        format!("Игра вышла без журнала (код {code})"),
                    ));
                }
                if follow.journal.done.is_none() {
                    return Err(
                        DemoError::new("GAME_EXITED").with_details(json!({"exitCode": code}))
                    );
                }
                // DONE дочитан: следующий круг — сразу.
                return Ok(Step {
                    done: false,
                    consumed: true,
                });
            }
            if active.host_at(slot).is_some_and(|host| host.closed()) {
                return Err(with_message("RENDER_HOST_FAILED", "Помощник вышел"));
            }
            if now.duration_since(follow.last_activity) > self.stall {
                return Err(DemoError::new("RENDER_TIMEOUT").with_details(json!({
                    "framesDone": pump.written,
                    "framesTotal": js_number(watch.frames_total),
                })));
            }
        }
        Ok(Step {
            done: false,
            consumed,
        })
    }

    /// Одна строка журнала.
    fn journal_line(
        &self,
        line: &Line,
        journal: &mut Journal,
        failure: &mut Option<DemoError>,
        segment: &mut Option<SegmentProgress>,
        count: usize,
    ) {
        if journal.first.is_none() {
            journal.first = Some(line.text.clone());
            // Другой протокол — не наш формат журнала.
            if line.text != ghrender::PROTOCOL && failure.is_none() {
                *failure = Some(with_message("GHRENDER_UNSUPPORTED", line.text.clone()));
            }
            return;
        }
        match line.key.as_str() {
            "SEGMENT" => {
                // Записей не больше, чем сегментов в плане: мод показывает каждый один раз.
                if journal.segments.len() >= count {
                    return;
                }
                journal.segments.push(line.fields.clone());
                let n = line.fields.number("n");
                let index = if n.fract() == 0.0 && n >= 1.0 && n <= count as f64 {
                    n as u32
                } else {
                    journal.segments.len() as u32
                };
                *segment = Some(SegmentProgress {
                    index,
                    count: count as u32,
                });
            }
            "TIMER" if journal.timers.len() < count * 4 + 16 => {
                journal.timers.push(line.fields.clone())
            }
            "SCALE" if journal.scales.len() <= count * 4 + 16 => {
                // Потерянная строка возврата к 1 сдвинула бы всё время видео после неё.
                if journal.scales.len() == count * 4 + 16 {
                    self.game.logger().warn(
                        "[demo] Ghosting -ghrender: строк SCALE больше, чем принимает журнал — \
                         время видео после них может не сойтись",
                    );
                }
                journal.scales.push(line.fields.clone())
            }
            "WARN" => self
                .game
                .logger()
                .warn(&format!("[demo] Ghosting -ghrender: {}", line.text)),
            "PIPE" => {
                // Формат кадров (BGRX или NV12 с видеокарты) — в журнал: от него зависит скорость.
                self.game
                    .logger()
                    .info(&format!("[demo] Ghosting -ghrender: {}", line.text));
                journal.pipe = Some(line.fields.clone());
            }
            "DONE" => journal.done = Some(line.fields.clone()),
            "FAIL" if failure.is_none() => *failure = Some(ghrender::fail_error(line)),
            _ => {}
        }
    }

    /// `consumeReady(...)`: готовый кадр (мод кладёт его переименованием) — в насос и удалить.
    fn consume_ready(
        pump: &mut Pump,
        file: &Path,
        fps: u32,
        video: &Path,
        ffmpeg: &Path,
    ) -> Result<(), DemoError> {
        let base = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Кадр может быть ненадолго занят (антивирус проверяет новый файл).
        let mut attempt = 0;
        let buffer = loop {
            match fs::read(file) {
                Ok(buffer) => break buffer,
                Err(error) if attempt >= 40 => {
                    let code = hlsr_core::js::errno::code(&error).unwrap_or_default();
                    return Err(with_message(
                        "RENDER_FAILED",
                        format!("Кадр {base} не читается: {code}"),
                    ));
                }
                Err(_) => {
                    attempt += 1;
                    thread::sleep(RETRY);
                }
            }
        };
        let info = source_render::tga_info(&buffer)
            .filter(|info| info.complete)
            .ok_or_else(|| with_message("RENDER_FAILED", format!("Кадр {base} не читается")))?;
        pump.frame(&buffer, &info, fps, video, ffmpeg)?;
        drop(buffer);
        // 0.4.9 после 20 попыток оставляет кадр молча; оставшиеся кадры копятся сверх запаса
        // `check_space` (≤ 90 на диске) — стоп с ошибкой.
        let mut attempt = 0;
        loop {
            match fs::remove_file(file) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) if attempt >= 40 => {
                    let code = hlsr_core::js::errno::code(&error).unwrap_or_default();
                    return Err(with_message(
                        "RENDER_FAILED",
                        format!("Кадр {base} не удаляется: {code}"),
                    ));
                }
                Err(_) => {
                    attempt += 1;
                    thread::sleep(RETRY);
                }
            }
        }
    }
}

impl Adapter for GhostingAdapter {
    fn render(&self, request: &RenderRequest) -> Result<Material, DemoError> {
        self.game
            .render(request.cancel, |active| self.render_job(request, active))
    }
}

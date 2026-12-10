//! Адаптер Ghosting в режиме мода `-ghrender` против 0.4.9 (`tests/fixtures/ghosting.json`,
//! `tools/reference/demo/ghosting.js`): признак в `client.dll`, имя рана, диапазон записей,
//! аргументы игры, стандартный конфиг/HUD, командная строка, разбор журнала `GHRENDER 2`, коды
//! `FAIL`, таймлайн, TGA и сам адаптер с подставными игрой (пишет журнал и кадры, как мод) и
//! FFmpeg. Дальше — строже 0.4.9 (решение 5: без старого пути) и настоящий FFmpeg на кадрах
//! подставной игры.

mod common;

use hlsr_core::json_text::js_number;
use hlsr_core::logger::MemoryLogger;
use hlsr_core::store::Store;
use hlsr_delivery::ports::FreeSpace;
use hlsr_demo::Marker;
use hlsr_demo::errors::DemoError;
use hlsr_demo::ffmpeg::Located;
use hlsr_demo::game_render::{Inspector, Ports, Registry, SteamStatus};
use hlsr_demo::ghosting::{self, Encoder, GhostingAdapter};
use hlsr_demo::ghrender::{self, Fields, GameArgs};
use hlsr_demo::jobs::{Adapter, Material, RenderProgress, RenderRequest};
use hlsr_demo::library::{self, Described, Entry};
use hlsr_demo::planner::Source;
use hlsr_demo::render_host::{Host, HostEvent, StartRequest};
use hlsr_demo::source_render::{self, Range};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/ghosting.json")).unwrap()
}

fn text(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().unwrap().iter().map(text).collect()
}

fn fields(value: &Value) -> Fields {
    Fields(
        value
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), text(v)))
            .collect(),
    )
}

fn markers_value(markers: &[Marker]) -> Value {
    Value::Array(markers.iter().map(Marker::to_value).collect())
}

fn marker_of(value: &Value) -> Marker {
    Marker {
        t: value["t"].as_f64().unwrap(),
        kind: match value["type"].as_str().unwrap() {
            "map" => "map",
            "timer" => "timer",
            "saveload" => "saveload",
            other => panic!("метка {other}"),
        },
        label: text(&value["label"]),
    }
}

fn cuts_value(cuts: &[source_render::Cut]) -> Value {
    Value::Array(
        cuts.iter()
            .map(|cut| json!({"from": js_number(cut.from), "to": js_number(cut.to)}))
            .collect(),
    )
}

fn error_value(error: &DemoError) -> Value {
    json!({
        "code": error.code,
        "message": error.message,
        "details": if error.details.is_empty() { Value::Null } else { Value::Object(error.details.clone()) },
    })
}

/// `writeClient(modDir, strings)` самотеста.
fn write_client(mod_dir: &Path, list: &[String]) {
    fs::create_dir_all(mod_dir.join("bin")).unwrap();
    let mut data = vec![0x90u8; 4096];
    data.extend(hlsr_core::js::latin1_bytes(&list.join("\0")));
    data.extend([0u8; 16]);
    fs::write(mod_dir.join("bin").join("client.dll"), data).unwrap();
}

// ---------------------------------------------------------------- чистая логика

#[test]
fn constants_match_049() {
    let f = fixture();
    assert_eq!(f["protocol"], ghrender::PROTOCOL);
    assert_eq!(f["maxClientBytes"], ghrender::MAX_CLIENT_BYTES);
    assert_eq!(f["stockHudCfg"], source_render::STOCK_HUD_CFG);
    for (from, to) in f["failCodes"].as_object().unwrap() {
        assert_eq!(ghrender::fail_code(from), to.as_str(), "{from}");
    }
    assert_eq!(ghrender::fail_code("SOMETHING_NEW"), None);
}

#[test]
fn client_caps_by_strings_with_cache_like_049() {
    let dir = tempfile::tempdir().unwrap();
    let mod_dir = dir.path().join("ghostingmod");
    let file = mod_dir.join("bin").join("client.dll");
    let stamp = UNIX_EPOCH + Duration::from_secs(1_793_534_400); // 2026-11-01T12:00:00Z
    // 0.4.9 сводит ошибку чтения к «не умеет»; здесь она видна вызывающему.
    let missing = ghrender::client_caps(&mod_dir).unwrap_err();
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    for step in fixture()["caps"].as_array().unwrap() {
        if step.get("strings").is_some() {
            write_client(&mod_dir, &strings(&step["strings"]));
        }
        if step["stamp"] == true {
            let handle = fs::File::options().write(true).open(&file).unwrap();
            handle
                .set_times(fs::FileTimes::new().set_accessed(stamp).set_modified(stamp))
                .unwrap();
        }
        if step["big"] == true {
            let mut handle = fs::File::options().write(true).open(&file).unwrap();
            handle.set_len(ghrender::MAX_CLIENT_BYTES + 1).unwrap();
            drop(handle);
            handle = fs::File::options().append(true).open(&file).unwrap();
            handle
                .write_all(b"-ghrender_out -ghrender_segments")
                .unwrap();
        }
        let caps = ghrender::client_caps(&mod_dir).unwrap_or_default();
        assert_eq!(
            json!({"ghrender": caps.ghrender, "segments": caps.segments}),
            step["caps"],
            "{}",
            step["name"]
        );
    }
}

#[test]
fn playlist_arg_entries_and_segments_like_049() {
    let f = fixture();
    let dir = tempfile::tempdir().unwrap();
    let mod_dir = dir.path().join("ghostingmod");
    for case in f["playlistArg"].as_array().unwrap() {
        let file = match case.get("parts") {
            Some(parts) => strings(parts)
                .iter()
                .fold(mod_dir.clone(), |p, part| p.join(part)),
            None => PathBuf::from(text(&case["absolute"])),
        };
        let arg = ghrender::playlist_arg(&mod_dir, &file.to_string_lossy());
        assert_eq!(json!(arg), case["arg"], "{case}");
    }
    for case in f["entriesInPlace"].as_array().unwrap() {
        let list: Vec<(String, Option<String>)> = case["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (text(&s["name"]), s.get("playlistFile").map(text)))
            .collect();
        let got = ghrender::entries_in_place(
            case["arg"].as_str().unwrap(),
            list.iter().map(|(n, f)| (n.as_str(), f.as_deref())),
        );
        assert_eq!(json!(got), case["inPlace"], "{case}");
    }
    for case in f["segmentsArg"].as_array().unwrap() {
        let indexes: Vec<usize> = case["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i.as_u64().unwrap() as usize)
            .collect();
        let got = ghrender::segments_arg(&indexes, case["whole"].as_u64().unwrap() as usize);
        assert_eq!(json!(got), case["arg"], "{case}");
    }
}

#[test]
fn config_arguments_and_command_lines_like_049() {
    let f = fixture();
    for case in f["config"].as_array().unwrap() {
        let plan = source_render::config_arguments(
            case["ownConfig"].as_bool().unwrap(),
            case["ownHud"].as_bool().unwrap(),
            "ghostingmod/hlsr-render/ab12cd34/std",
        );
        assert_eq!(json!(plan.args), case["args"], "{case}");
        assert_eq!(json!(plan.files), case["files"], "{case}");
    }
    for case in f["gameArguments"].as_array().unwrap() {
        let input = &case["input"];
        let config = input.get("config").map(strings).unwrap_or_default();
        let segments = input.get("segments").map(text);
        let args = ghrender::game_arguments(&GameArgs {
            width: input["width"].as_u64().unwrap() as u32,
            height: input["height"].as_u64().unwrap() as u32,
            fps: input["fps"].as_u64().unwrap() as u32,
            keyhud: input["keyhud"].as_bool().unwrap(),
            integrity: input["integrity"].as_bool().unwrap(),
            playlist: input["playlist"].as_str().unwrap(),
            out: input["out"].as_str().unwrap(),
            segments: segments.as_deref(),
            lead: false,
            config: &config,
            pipe: None,
        });
        assert_eq!(json!(args), case["args"], "{input}");
    }
    for case in f["commandLine"].as_array().unwrap() {
        let line = source_render::command_line(&text(&case["exe"]), &strings(&case["args"]));
        assert_eq!(line, text(&case["line"]));
    }
}

#[test]
fn journal_lines_and_fail_codes_like_049() {
    let f = fixture();
    for case in f["parseLine"].as_array().unwrap() {
        let got = ghrender::parse_line(case["line"].as_str().unwrap()).map_or(
            Value::Null,
            |line| json!({"key": line.key, "fields": line.fields.to_value(), "text": line.text}),
        );
        assert_eq!(got, case["parsed"], "{}", case["line"]);
    }
    for case in f["failError"].as_array().unwrap() {
        let line = ghrender::parse_line(case["line"].as_str().unwrap()).unwrap();
        let error = ghrender::fail_error(&line);
        assert_eq!(
            error_value(&error),
            json!({"code": case["code"], "message": case["message"], "details": case["details"]}),
            "{}",
            case["line"]
        );
    }
}

#[test]
fn timeline_and_range_start_like_049() {
    let f = fixture();
    for case in f["timeline"].as_array().unwrap() {
        let input = &case["input"];
        let list = |key: &str| -> Vec<Fields> {
            input[key].as_array().unwrap().iter().map(fields).collect()
        };
        let starts: Vec<f64> = input["starts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        let out = ghrender::timeline_of(
            &list("segments"),
            &list("timers"),
            &[],
            input["frames"].as_f64().unwrap(),
            input["fps"].as_f64().unwrap(),
            &starts,
            input["total"].as_f64().unwrap_or(f64::NAN),
        );
        assert_eq!(
            json!({"offset": js_number(out.offset), "cuts": cuts_value(&out.cuts), "markers": markers_value(&out.markers)}),
            case["out"],
            "{}",
            input["name"]
        );
    }
    for case in f["rangeStart"].as_array().unwrap() {
        let input = &case["input"];
        let markers = input["markers"]
            .as_array()
            .unwrap()
            .iter()
            .map(marker_of)
            .collect();
        let range = input["range"].as_object().map(|r| Range {
            from: r["from"].as_f64().unwrap(),
            to: r["to"].as_f64().unwrap(),
        });
        let out = ghrender::with_range_start(markers, range);
        assert_eq!(markers_value(&out), case["out"], "{}", input["range"]);
    }
}

/// Карта ускоряет катсцену (`host_timescale 10`): мод пишет `SCALE`, кадр видео на таком отрезке —
/// десять кадров игры. Числа — из рендера d3_citadel_05 и d3_breen_01 (кадры 242–766 и 849–2329).
#[test]
fn timeline_follows_scale_lines() {
    use hlsr_demo::planner::{Timing, material_time, normalize_cuts};
    let line = |text: &str| ghrender::parse_line(text).unwrap().fields;
    let segments = [
        line(
            "SEGMENT n=1 entry=1/2 frame=0 kind=start map=d3_citadel_05 start=2748.800 end=2841.410 timer=2747.386",
        ),
        line(
            "SEGMENT n=2 entry=2/2 frame=839 kind=map map=d3_breen_01 start=2841.420 end=3098.020 timer=2839.980",
        ),
    ];
    let scales = [
        line("SCALE frame=242 value=10"),
        line("SCALE frame=766 value=1"),
        line("SCALE frame=849 value=10"),
        line("SCALE frame=2329 value=1"),
    ];
    let out = ghrender::timeline_of(
        &segments,
        &[],
        &scales,
        2914.0,
        60.0,
        &[100.0, 192.6],
        449.2,
    );
    let fast: Vec<_> = out.cuts.iter().filter(|cut| cut.keep != 0.0).collect();
    assert_eq!(fast.len(), 2, "{:?}", out.cuts);
    assert_eq!(
        (fast[0].from, fast[0].to, fast[0].keep),
        (104.033, 191.367, 0.1)
    );
    assert_eq!(
        (fast[1].from, fast[1].to, fast[1].keep),
        (192.767, 439.433, 0.1)
    );
    // Вторая карта начинается там же, где в плейлисте: поездка заняла своё время демо.
    assert_eq!(
        out.markers
            .iter()
            .filter(|m| m.kind == "map")
            .map(|m| m.t)
            .collect::<Vec<_>>(),
        [100.0, 192.6]
    );

    let timing = Timing {
        offset: out.offset,
        cuts: normalize_cuts(&out.cuts),
    };
    let frame = |t: f64| material_time(t, &timing) * 60.0;
    let near = |got: f64, want: f64| assert!((got - want).abs() < 0.5, "{got} вместо {want}");
    near(frame(104.033), 242.0); // начало поездки
    near(frame(104.033 + 43.667), 504.0); // её середина: 262 кадра по 10 кадров игры
    near(frame(191.367), 766.0); // конец
    near(frame(192.6), 839.0); // вторая карта
    near(frame(439.433 + 5.0), 2329.0 + 300.0); // 5 с после второй поездки
    near(frame(449.2), 2914.0); // конец материала

    // Копии: вторая начинается с масштаба 1, хотя первая кончилась на 10.
    let (first, second) = (
        [line("SCALE frame=242 value=10")],
        [line("SCALE frame=10 value=10")],
    );
    let joined = ghrender::joined_scales(&[(&first, 0.0), (&second, 839.0)]);
    let got: Vec<_> = joined
        .iter()
        .map(|l| (l.number("frame"), l.number("value")))
        .collect();
    assert_eq!(
        got,
        [(0.0, 1.0), (242.0, 10.0), (839.0, 1.0), (849.0, 10.0)]
    );
}

#[test]
fn tga_info_like_049() {
    for case in fixture()["tga"].as_array().unwrap() {
        let hex = case["hex"].as_str().unwrap();
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect();
        let got = source_render::tga_info(&bytes).map_or(Value::Null, |info| {
            json!({"width": info.width, "height": info.height, "bpp": info.bpp, "pixFmt": info.pix_fmt,
                "topDown": info.top_down, "offset": info.offset, "bytes": info.bytes, "complete": info.complete})
        });
        assert_eq!(got, case["info"], "{}", case["name"]);
    }
}

// ---------------------------------------------------------------- подставная игра

/// Мод в подставной игре: журнал, кадры `f_NNNN.tga` переименованием, `audio.wav` к `DONE`,
/// выход после `DONE`/`FAIL` (как `FakeHost` самотеста 0.4.9).
#[derive(Default)]
struct Game {
    mod_dir: PathBuf,
    journal: Vec<String>,
    total_frames: u32,
    exit_after_journal: bool,
    /// Первая строка вместо `GHRENDER 2`.
    protocol: Option<String>,
    /// Мод молчит (нет режима `-ghrender`).
    silent: bool,
    /// Мод не создал журнал и вышел с кодом 2.
    exit_silently: bool,
    /// Пауза перед строкой журнала (отмена посреди рендера).
    line_pause: Option<Duration>,
    /// Мод не открыл трубу кадров (`FAIL code=PIPE_FAILED open`).
    pipe_broken: bool,
    /// Кадры трубы — NV12 с видеокарты, не BGRX.
    pipe_nv12: bool,
    /// Копия с этим `-ghrender_segments` шлёт BGRX и при `pipe_nv12` (её NV12 не сошёлся).
    nv12_off: Option<String>,
    /// Журнал и кадры копии по `-ghrender_segments` (рендер несколькими копиями).
    parts: Vec<(String, Vec<String>, u32)>,
    launches: Mutex<Vec<StartRequest>>,
    resets: Mutex<Vec<bool>>,
    segments_arg: Mutex<Option<String>>,
}

#[derive(Default)]
struct Shared {
    exit: Mutex<Option<u32>>,
    events: Mutex<Vec<HostEvent>>,
    stop: AtomicBool,
}

impl Shared {
    fn exited(&self, code: u32) {
        *self.exit.lock().unwrap() = Some(code);
        self.events.lock().unwrap().push(HostEvent::Exited { code });
    }
}

struct FakeHost {
    game: Arc<Game>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    reset_only: bool,
    stopped: bool,
    pending: Option<bool>,
    audio_reset: Option<bool>,
}

/// Аргументы командной строки, как `argv` самотеста.
fn argv(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            let mut word = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => {
                        word.push(c);
                        word.extend(chars.next());
                    }
                    _ => word.push(c),
                }
            }
            out.push(word);
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek().filter(|c| !c.is_whitespace()) {
                word.push(c);
                chars.next();
            }
            out.push(word);
        }
    }
    out
}

fn tga_frame(n: u32) -> Vec<u8> {
    let mut data = vec![0u8; 18 + 8 * 4 * 3];
    data[2] = 2;
    data[12..14].copy_from_slice(&8u16.to_le_bytes());
    data[14..16].copy_from_slice(&4u16.to_le_bytes());
    data[16] = 24;
    data[18] = (n & 0xff) as u8;
    data[19] = (n >> 8) as u8;
    data
}

fn simulate(game: Arc<Game>, shared: Arc<Shared>, args: Vec<String>) {
    let value = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|at| args.get(at + 1).cloned())
    };
    let out = value("-ghrender_out")
        .unwrap()
        .split('/')
        .fold(game.mod_dir.clone(), |p, part| p.join(part));
    fs::create_dir_all(&out).unwrap();
    let log = |line: &str| {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(out.join("ghrender.log"))
            .unwrap();
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    };
    let stopped = || shared.stop.load(Ordering::SeqCst);
    let sleep = |ms| thread::sleep(Duration::from_millis(ms));
    if game.exit_silently {
        sleep(20);
        shared.exited(2);
        return;
    }
    if game.silent {
        while !stopped() {
            sleep(10);
        }
        return;
    }
    let mut frame = 0u32;
    sleep(20);
    log(game.protocol.as_deref().unwrap_or(ghrender::PROTOCOL));
    // `-ghrender_pipe`: кадры 8×4 (BGRX или NV12) подряд в трубу лаунчера, перед первым — строка
    // `PIPE`; труба закрывается с выходом.
    let mut pipe = None;
    if let Some(path) = value("-ghrender_pipe") {
        if game.pipe_broken {
            log("FAIL code=PIPE_FAILED open frames=0");
            sleep(30);
            shared.exited(1);
            return;
        }
        pipe = Some(fs::OpenOptions::new().write(true).open(path).unwrap());
    }
    let segments = value("-ghrender_segments");
    let nv12 = game.pipe_nv12 && (game.nv12_off.is_none() || segments != game.nv12_off);
    let mut write_frame = |frame: &mut u32| {
        if let Some(pipe) = pipe.as_mut() {
            let (layout, bytes) = if nv12 {
                ("bits=12 format=nv12", 8 * 4 * 3 / 2)
            } else {
                ("bits=32 format=bgrx", 8 * 4 * 4)
            };
            if *frame == 0 {
                log(&format!(
                    "PIPE width=8 height=4 {layout} rows=topdown queue=0"
                ));
            }
            let mut data = vec![0u8; bytes];
            data[0] = (*frame & 0xff) as u8;
            data[1] = (*frame >> 8) as u8;
            pipe.write_all(&data).unwrap();
        } else {
            let tmp = out.join(format!("raw_{frame}.tga"));
            fs::write(&tmp, tga_frame(*frame)).unwrap();
            fs::rename(&tmp, out.join(format!("f_{frame:04}.tga"))).unwrap();
        }
        *frame += 1;
    };
    let (journal, total_frames) = game
        .parts
        .iter()
        .find(|(arg, ..)| Some(arg) == segments.as_ref())
        .map_or((&game.journal, game.total_frames), |(_, journal, total)| {
            (journal, *total)
        });
    *game.segments_arg.lock().unwrap() = segments;
    for line in journal {
        if stopped() {
            return;
        }
        if let Some(pause) = game.line_pause {
            thread::sleep(pause);
        }
        if line.starts_with("SEGMENT ")
            && let Some(at) = line.find("frame=")
        {
            let digits: String = line[at + 6..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            while frame < digits.parse::<u32>().unwrap() {
                write_frame(&mut frame);
            }
        }
        let done = line.starts_with("DONE");
        if done || line.starts_with("FAIL") {
            if done {
                while frame < total_frames {
                    write_frame(&mut frame);
                }
                fs::write(out.join("audio.wav"), b"RIFF\0\0\0\0WAVE").unwrap();
            }
            log(line);
            sleep(30);
            shared.exited(if done { 0 } else { 1 });
            return;
        }
        log(line);
        sleep(5);
    }
    if game.exit_after_journal {
        shared.exited(0);
    }
}

impl Host for FakeHost {
    fn start(&mut self, request: &StartRequest) -> Result<u32, DemoError> {
        self.game.launches.lock().unwrap().push(request.clone());
        self.reset_only = request.reset_only;
        let mut events = self.shared.events.lock().unwrap();
        if request.reset_only {
            events.push(HostEvent::Started {
                pid: 0,
                desktop: String::new(),
            });
            return Ok(0);
        }
        let (game, shared) = (self.game.clone(), self.shared.clone());
        let args = argv(&request.command_line);
        self.thread = Some(thread::spawn(move || simulate(game, shared, args)));
        events.push(HostEvent::Started {
            pid: 77,
            desktop: String::new(),
        });
        events.push(HostEvent::Muted {
            pid: 77,
            device: 0,
            was: false,
        });
        Ok(77)
    }

    fn events(&mut self) -> Vec<HostEvent> {
        std::mem::take(&mut *self.shared.events.lock().unwrap())
    }

    fn stop(&mut self, reset: bool) {
        if std::mem::replace(&mut self.stopped, true) {
            return;
        }
        if !self.reset_only {
            self.game.resets.lock().unwrap().push(reset);
        }
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        let reset = reset || self.reset_only;
        let mut events = self.shared.events.lock().unwrap();
        if reset {
            events.push(HostEvent::AudioReset { ok: true });
            self.audio_reset = Some(true);
        }
        self.pending = Some(!reset);
        events.push(HostEvent::Stopped {
            code: Some(0),
            alone: true,
            pending: !reset,
        });
    }

    fn exit_code(&self) -> Option<u32> {
        *self.shared.exit.lock().unwrap()
    }

    fn closed(&self) -> bool {
        self.stopped
    }

    fn pending(&self) -> Option<bool> {
        self.pending
    }

    fn audio_reset(&self) -> Option<bool> {
        self.audio_reset
    }
}

/// Реестр игрока: ключ → JSON, снимок — JSON (как в самотесте).
#[derive(Clone, Default)]
struct FakeRegistry(Arc<Mutex<Map<String, Value>>>);

impl Registry for FakeRegistry {
    fn exists(&self, key: &str) -> Result<bool, DemoError> {
        Ok(self.0.lock().unwrap().contains_key(key))
    }

    fn export_key(&self, key: &str, file: &Path) -> Result<(), DemoError> {
        let value = self
            .0
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or(Value::Null);
        fs::write(file, value.to_string()).unwrap();
        Ok(())
    }

    fn delete_key(&self, key: &str) -> Result<(), DemoError> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }

    fn import_file(&self, key: &str, file: &Path) -> Result<(), DemoError> {
        let value = serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap();
        self.0.lock().unwrap().insert(key.to_owned(), value);
        Ok(())
    }
}

struct NoProcesses;

impl Inspector for NoProcesses {
    fn find_by_image_name(&self, _image: &str) -> Result<Vec<Option<String>>, String> {
        Ok(Vec::new())
    }

    fn same_path(&self, left: &str, right: &str) -> bool {
        left == right
    }
}

struct Plenty;

impl FreeSpace for Plenty {
    fn free_bytes(&self, _dir: &Path) -> Option<u64> {
        Some(1_000_000_000_000_000)
    }
}

#[derive(Default)]
struct Sink {
    spawns: Vec<Value>,
    frames: Vec<u32>,
    /// Кадры каждого запуска FFmpeg (по номеру в `spawns`).
    parts: Vec<Vec<u32>>,
}

/// Подставной FFmpeg и номер его запуска в `Sink::spawns`.
struct FakeEncoder(Arc<Mutex<Sink>>, usize);

impl Encoder for FakeEncoder {
    fn write(&mut self, pixels: &[u8]) -> Result<(), DemoError> {
        let tag = u32::from(pixels[0]) + u32::from(pixels[1]) * 256;
        let mut sink = self.0.lock().unwrap();
        sink.frames.push(tag);
        if sink.parts.len() <= self.1 {
            sink.parts.resize(self.1 + 1, Vec::new());
        }
        sink.parts[self.1].push(tag);
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<(), DemoError> {
        Ok(())
    }
}

const RUN_DURATIONS: [f64; 5] = [3.0, 0.01, 4.0, 0.01, 2.98];

/// Сценарий: игра с ранами `run1` в `demos/` мода, корень заданий, реестр, Store.
struct Scenario {
    _temp: tempfile::TempDir,
    dir: PathBuf,
    mod_dir: PathBuf,
    jobs_root: PathBuf,
    job_dir: PathBuf,
    item: Described,
    game: Arc<Game>,
    registry: FakeRegistry,
    store: Arc<Mutex<Store>>,
    logger: Arc<MemoryLogger>,
    sink: Arc<Mutex<Sink>>,
    adapter: GhostingAdapter,
}

impl Scenario {
    fn new(game: Game, client: &[&str], stall: Duration, real_ffmpeg: bool) -> Scenario {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let install = dir.join("game");
        let mod_dir = install.join("ghostingmod");
        fs::create_dir_all(&mod_dir).unwrap();
        fs::write(install.join("hl2.exe"), "").unwrap();
        write_client(
            &mod_dir,
            &client.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        );
        let segments: Vec<Value> = RUN_DURATIONS
            .iter()
            .enumerate()
            .map(|(i, d)| json!({"map": if i < 4 { "m1" } else { "m2" }, "duration": d}))
            .collect();
        let playlist = common::write_ghosting_run(
            &mod_dir.join("demos"),
            "run1",
            &json!(segments),
            &json!({}),
        );
        let item = describe_playlist(&playlist, "run1");
        let jobs_root = dir.join("jobs");
        let job_dir = jobs_root.join("abcdef0123456789");
        fs::create_dir_all(&job_dir).unwrap();
        let registry = FakeRegistry::default();
        registry.0.lock().unwrap().insert(
            ghosting::REGISTRY_KEY.to_owned(),
            json!({"ScreenWidth": 2560}),
        );
        let store = Arc::new(Mutex::new(Store::open(
            dir.join("demo-tool.json"),
            json!({}),
        )));
        let logger = Arc::new(MemoryLogger::default());
        let game = Arc::new(Game {
            mod_dir: mod_dir.clone(),
            ..game
        });
        let factory_game = game.clone();
        let found = install.clone();
        let ports = Ports {
            windows: true,
            jobs_root: Some(jobs_root.clone()),
            store: Some(store.clone()),
            logger: logger.clone(),
            registry: Box::new(registry.clone()),
            inspector: Box::new(NoProcesses),
            install_path: Box::new(move || Some(found.clone())),
            game_running: Box::new(|_| false),
            game_busy: Box::new(|| false),
            steam_status: Box::new(|| SteamStatus {
                ok: true,
                code: None,
            }),
            screen_size: Box::new(|| Some((1920, 1080))),
            host_factory: Box::new(move || {
                Box::new(FakeHost {
                    game: factory_game.clone(),
                    shared: Arc::new(Shared::default()),
                    thread: None,
                    reset_only: false,
                    stopped: false,
                    pending: None,
                    audio_reset: None,
                }) as Box<dyn Host>
            }),
        };
        let sink = Arc::new(Mutex::new(Sink::default()));
        let mut adapter = GhostingAdapter::new(ports, Arc::new(Plenty))
            .with_timeouts(Duration::from_secs(3), stall);
        if !real_ffmpeg {
            let spawn_sink = sink.clone();
            adapter = adapter.with_encoder(Box::new(move |exe: &Path, args: &[String]| {
                let mut sink = spawn_sink.lock().unwrap();
                sink.spawns
                    .push(json!({"exe": exe.to_string_lossy(), "args": args}));
                let index = sink.spawns.len() - 1;
                Ok(Box::new(FakeEncoder(spawn_sink.clone(), index)) as Box<dyn Encoder>)
            }));
        }
        Scenario {
            _temp: temp,
            dir,
            mod_dir,
            jobs_root,
            job_dir,
            item,
            game,
            registry,
            store,
            logger,
            sink,
            adapter,
        }
    }

    /// Пути сценария — `<scenario>`, «/».
    fn rel(&self, value: &Value) -> Value {
        let dir = self.dir.to_string_lossy().into_owned();
        match value {
            Value::String(s) if s.contains(&dir) => {
                Value::String(s.replace(&dir, "<scenario>").replace('\\', "/"))
            }
            Value::Array(items) => Value::Array(items.iter().map(|v| self.rel(v)).collect()),
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), self.rel(v))).collect())
            }
            other => other.clone(),
        }
    }

    fn render(
        &self,
        options: &Value,
        ffmpeg: &Located,
        cancel: &dyn Fn() -> bool,
        progress: &dyn Fn(&RenderProgress),
    ) -> Result<Material, DemoError> {
        let mut range = Range {
            from: 0.0,
            to: self.item.duration.unwrap(),
        };
        if let Some(from) = options["range"]["from"].as_f64() {
            range.from = from;
        }
        if let Some(to) = options["range"]["to"].as_f64() {
            range.to = to;
        }
        let direct = options.get("direct").map(strings);
        let request = RenderRequest {
            item: &self.item,
            range,
            fps: 60,
            width: 8,
            height: 4,
            audio: options["audio"] != false,
            keyhud: options["keyhud"] != false,
            integrity: options["integrity"] == true,
            hud: true,
            own_config: options["ownConfig"] != false,
            own_hud: options["ownHud"] != false,
            music: options["music"] != false,
            job_dir: &self.job_dir,
            ffmpeg,
            cancel,
            on_progress: progress,
            direct: direct.as_deref(),
        };
        self.adapter.render(&request)
    }

    fn registry_value(&self) -> Value {
        self.registry
            .0
            .lock()
            .unwrap()
            .get(ghosting::REGISTRY_KEY)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn render_dir(&self) -> bool {
        self.mod_dir.join("hlsr-render").exists()
    }

    fn launches(&self) -> Vec<StartRequest> {
        self.game.launches.lock().unwrap().clone()
    }
}

fn describe_playlist(playlist: &Path, name: &str) -> Described {
    library::describe(&Entry {
        id: "id".into(),
        kind: "playlist",
        source: "manual",
        game_id: None,
        name: name.into(),
        files: vec![playlist.to_string_lossy().into_owned()],
        mtime_ms: 0.0,
        series_missing: None,
    })
}

fn fake_ffmpeg() -> Located {
    Located {
        ffmpeg: PathBuf::from("ffmpeg"),
        ffprobe: PathBuf::from("ffprobe"),
        source: "path",
    }
}

const PROTOCOL_2: [&str; 3] = ["-ghrender", "-ghrender_out", "-ghrender_segments"];

fn material_value(material: &Material) -> Value {
    let Source::Video(video) = &material.video else {
        panic!("кадры вместо видео");
    };
    json!({
        "video": video,
        "audio": material.audio,
        "offset": js_number(material.offset.unwrap()),
        "cuts": cuts_value(&material.cuts),
        "timeline": markers_value(&material.timeline),
        "profile": material.profile,
        "launches": js_number(material.launches.unwrap()),
        "segments": js_number(material.segments.unwrap()),
        "frames": js_number(material.frames.unwrap()),
    })
}

/// Строки сценария 0.4.9 с путём `<root>/sN` — `<scenario>`.
fn expected_rel(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            let Some(at) = text.find("<root>/s") else {
                return value.clone();
            };
            let digits = text[at + 8..]
                .find(|c: char| !c.is_ascii_digit())
                .map_or(text.len(), |n| at + 8 + n);
            Value::String(format!("{}<scenario>{}", &text[..at], &text[digits..]))
        }
        Value::Array(items) => Value::Array(items.iter().map(expected_rel).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), expected_rel(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Журнал без замеров времени («, N с»).
fn timeless(logger: &MemoryLogger, scenario: &Scenario) -> Value {
    let lines: Vec<Value> = logger
        .take()
        .into_iter()
        .map(|(level, message)| {
            let message = match message.rfind(", ") {
                Some(at)
                    if message.ends_with(" с")
                        && message[at + 2..message.len() - 3]
                            .chars()
                            .all(|c| c.is_ascii_digit()) =>
                {
                    format!("{}, <N> с", &message[..at])
                }
                _ => message,
            };
            json!([level, message])
        })
        .collect();
    scenario.rel(&Value::Array(lines))
}

#[test]
fn adapter_renders_like_049() {
    for case in fixture()["adapter"].as_array().unwrap() {
        let name = text(&case["name"]);
        let options = &case["options"];
        let game = Game {
            journal: strings(&options["journal"]),
            total_frames: options["totalFrames"].as_u64().unwrap() as u32,
            exit_after_journal: options["exitAfterJournal"] == true,
            ..Game::default()
        };
        let stall = options["stallMs"]
            .as_u64()
            .map_or(Duration::from_secs(75), Duration::from_millis);
        let s = Scenario::new(game, &PROTOCOL_2, stall, false);
        assert_eq!(
            js_number(s.item.duration.unwrap()),
            case["duration"],
            "{name}"
        );
        let progress = Mutex::new(Vec::new());
        let result = s.render(
            options,
            &fake_ffmpeg(),
            &|| false,
            &|info: &RenderProgress| progress.lock().unwrap().push(info.clone()),
        );
        let result = match &result {
            Ok(material) => json!({"material": material_value(material)}),
            Err(error) => json!({"error": error_value(error)}),
        };
        let launches: Vec<Value> = s
            .launches()
            .iter()
            .map(|l| {
                json!({"exe": l.exe.to_string_lossy(), "cwd": l.cwd.to_string_lossy(), "commandLine": l.command_line,
                    "mute": l.mute, "unmuteAll": l.unmute_all, "resetCommandLine": l.reset_command_line})
            })
            .collect();
        let sink = s.sink.lock().unwrap();
        let frames = &sink.frames;
        let mut job_files: Vec<String> = fs::read_dir(&s.job_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        job_files.sort();
        let pending = s
            .store
            .lock()
            .unwrap()
            .get(ghosting::UNMUTE_PENDING)
            .cloned()
            .unwrap_or(Value::Null);
        let got = json!({
            "launches": s.rel(&json!(launches)),
            "segmentsArg": s.game.segments_arg.lock().unwrap().clone(),
            "ffmpeg": s.rel(&json!(sink.spawns)),
            "frames": {"count": frames.len(), "first": frames.iter().take(3).collect::<Vec<_>>(),
                "last": frames.last().map(|f| vec![*f]).unwrap_or_default()},
            "result": s.rel(&result),
            "resets": s.game.resets.lock().unwrap().clone(),
            "registry": s.registry_value(),
            "renderDir": s.render_dir(),
            "jobFiles": job_files,
            "pending": pending,
            "logs": timeless(&s.logger, &s),
        });
        for key in got.as_object().unwrap().keys() {
            assert_eq!(got[key], expected_rel(&case[key]), "{name}: {key}");
        }
        // Номер сегмента в прогрессе — в пределах плана, даже при чужом n= в журнале.
        for info in progress.lock().unwrap().iter() {
            if let Some(segment) = info.segment {
                assert!(
                    segment.index >= 1 && segment.index <= segment.count,
                    "{name}"
                );
            }
        }
        assert!(!s.adapter.game().is_active(), "{name}");
    }
}

#[test]
fn reset_mute_without_export_like_049() {
    let expected = fixture()["resetMute"].clone();
    let s = Scenario::new(Game::default(), &PROTOCOL_2, Duration::from_secs(75), false);
    s.store
        .lock()
        .unwrap()
        .set(ghosting::UNMUTE_PENDING, Value::Bool(true));
    assert_eq!(
        json!(s.adapter.game().mute_reset_blocker()),
        expected["blocker"]
    );
    assert_eq!(json!(s.adapter.reset_mute()), expected["ok"]);
    let launch = &s.launches()[0];
    let id = |line: &str| -> String {
        let at = line.find("hlsr-render/").unwrap() + 12;
        line.replace(&line[at..at + 8], "<id>")
    };
    let got = json!({
        "exe": launch.exe.to_string_lossy(),
        "cwd": launch.cwd.to_string_lossy(),
        "commandLine": id(&launch.command_line),
        "resetCommandLine": id(&launch.reset_command_line),
        "resetOnly": launch.reset_only,
    });
    assert_eq!(s.rel(&got), expected_rel(&expected["launch"]));
    assert_eq!(
        s.store
            .lock()
            .unwrap()
            .get(ghosting::UNMUTE_PENDING)
            .cloned(),
        Some(expected["pending"].clone())
    );
    assert_eq!(s.registry_value(), expected["registry"]);
    assert_eq!(json!(s.render_dir()), expected["renderDir"]);
}

// ---------------------------------------------------------------- строже 0.4.9

fn journal_049() -> Vec<String> {
    strings(&fixture()["adapter"][0]["options"]["journal"])
}

fn assert_restored(s: &Scenario, what: &str) {
    assert_eq!(s.registry_value(), json!({"ScreenWidth": 2560}), "{what}");
    assert!(!s.render_dir(), "{what}");
    assert!(!s.adapter.game().is_active(), "{what}");
    assert!(!s.jobs_root.join(ghosting::MARKER).exists(), "{what}");
}

// ---------------------------------------------------------------- труба кадров

const PIPE_CLIENT: [&str; 5] = [
    "-ghrender",
    "-ghrender_out",
    "-ghrender_segments",
    "-ghrender_pipe",
    "-ghrender_lead",
];

fn pipe_game(pipe_broken: bool) -> Game {
    Game {
        journal: journal_049(),
        total_frames: fixture()["adapter"][0]["options"]["totalFrames"]
            .as_u64()
            .unwrap() as u32,
        pipe_broken,
        ..Game::default()
    }
}

fn pipe_arg(launch: &StartRequest) -> Option<String> {
    let args = argv(&launch.command_line);
    let at = args.iter().position(|a| a == "-ghrender_pipe")?;
    args.get(at + 1).cloned()
}

/// Мод с `-ghrender_pipe`: кадры идут трубой, файлов кадров нет; с аргументами итогового
/// кодировщика видео сразу итоговое (`video.mp4`), без них — промежуточное, как у файлов.
#[test]
fn pipe_frames_reach_ffmpeg_in_order() {
    let codec = ["-c:v", "h264_nvenc", "-pix_fmt", "yuv420p"];
    for (direct, nv12) in [(false, false), (true, false), (false, true), (true, true)] {
        let s = Scenario::new(
            Game {
                pipe_nv12: nv12,
                ..pipe_game(false)
            },
            &PIPE_CLIENT,
            Duration::from_secs(75),
            false,
        );
        let total = s.game.total_frames;
        let options = if direct {
            json!({"direct": codec})
        } else {
            json!({})
        };
        let fractions = Mutex::new(Vec::new());
        let material = s
            .render(&options, &fake_ffmpeg(), &|| false, &|info| {
                fractions.lock().unwrap().push(info.fraction)
            })
            .unwrap();
        let launches = s.launches();
        assert_eq!(launches.len(), 1, "{direct}");
        assert!(pipe_arg(&launches[0]).is_some_and(|pipe| !pipe.is_empty()));
        let sink = s.sink.lock().unwrap();
        assert_eq!(sink.frames, (0..total).collect::<Vec<_>>(), "{direct}");
        assert_eq!(sink.spawns.len(), 1, "{direct}");
        let args = strings(&sink.spawns[0]["args"]);
        let pair = |a: &str, b: &str| args.windows(2).any(|w| w[0] == a && w[1] == b);
        assert!(pair("-s", "8x4"), "{args:?}");
        // NV12 кодировщик берёт как есть (и на входе, и на выходе), с метками цвета; BGRX — нет.
        let count = |value: &str| args.iter().filter(|a| *a == value).count();
        assert_eq!(
            (
                count("bgr0"),
                count("nv12"),
                count("yuv420p"),
                count("bt709")
            ),
            if nv12 { (0, 2, 0, 6) } else { (1, 0, 1, 0) },
            "{args:?}"
        );
        // Половина меток и свой `-pix_fmt` — у входа, до `-i`.
        let input = args.iter().position(|a| a == "-i").unwrap();
        let before = |value: &str| args[..input].iter().filter(|a| *a == value).count();
        assert_eq!(
            (before("nv12"), before("bt709"), before("tv")),
            if nv12 { (1, 3, 1) } else { (0, 0, 0) },
            "{args:?}"
        );
        assert!(!args.iter().any(|a| a == "vflip"), "{args:?}");
        let (encoder, name) = if direct {
            ("h264_nvenc", "video.mp4")
        } else {
            ("libx264", "video.mkv")
        };
        assert!(pair("-c:v", encoder), "{args:?}");
        let video = s.job_dir.join(name).to_string_lossy().into_owned();
        assert_eq!(args.last(), Some(&video));
        assert_eq!(material.video, Source::Video(video));
        assert_eq!(material.direct, direct);
        assert_eq!(material.frames, Some(f64::from(total)));
        assert_eq!(material.profile.as_deref(), Some(ghosting::PIPE_PROFILE));
        assert!(material.audio.is_some(), "{direct}");
        assert!(fractions.lock().unwrap().iter().any(|f| *f > 0.0));
        assert_eq!(
            s.adapter.estimate_profile(&s.item, None, 60.0).key,
            ghosting::PIPE_PROFILE
        );
        assert_restored(&s, "труба кадров");
    }
}

/// «Музыка игры» выключена — `+snd_musicvolume 0` в командной строке; включена — команды нет.
#[test]
fn music_off_mutes_the_game_music() {
    for music in [true, false] {
        let s = Scenario::new(
            pipe_game(false),
            &PIPE_CLIENT,
            Duration::from_secs(75),
            false,
        );
        s.render(&json!({"music": music}), &fake_ffmpeg(), &|| false, &|_| {})
            .unwrap();
        let args = argv(&s.launches()[0].command_line);
        let muted = args
            .windows(2)
            .any(|w| w[0] == "+snd_musicvolume" && w[1] == "0");
        assert_eq!(muted, !music, "{args:?}");
    }
}

/// Труба не заработала до первого кадра: игра запускается ещё раз, кадры — файлами, и видео
/// промежуточное, хотя аргументы итогового кодировщика были.
#[test]
fn broken_pipe_falls_back_to_frame_files() {
    let s = Scenario::new(
        pipe_game(true),
        &PIPE_CLIENT,
        Duration::from_secs(75),
        false,
    );
    let total = s.game.total_frames;
    let material = s
        .render(
            &json!({"direct": ["-c:v", "h264_nvenc"]}),
            &fake_ffmpeg(),
            &|| false,
            &|_| {},
        )
        .unwrap();
    let launches = s.launches();
    assert_eq!(launches.len(), 2);
    assert!(pipe_arg(&launches[0]).is_some() && pipe_arg(&launches[1]).is_none());
    // Mute первой попытки — свой: вторая его не теряет, снимает конец задания.
    assert!(!launches[0].unmute_all && launches[1].unmute_all);
    assert_eq!(*s.game.resets.lock().unwrap(), [false, true]);
    let sink = s.sink.lock().unwrap();
    assert_eq!(sink.frames, (0..total).collect::<Vec<_>>());
    let args = strings(&sink.spawns[0]["args"]);
    assert!(args.iter().any(|a| a == "libx264") && args.iter().any(|a| a == "vflip"));
    assert!(!material.direct);
    assert_eq!(material.profile.as_deref(), Some(ghosting::PROFILE));
    assert_eq!(
        material.video,
        Source::Video(s.job_dir.join("video.mkv").to_string_lossy().into_owned())
    );
    assert!(
        s.logger
            .take()
            .iter()
            .any(|(_, message)| message.contains("труба кадров не заработала")),
    );
    assert_restored(&s, "откат на файлы");
}

#[test]
fn without_ghrender_there_is_no_old_path() {
    // client.dll без -ghrender (1.0.12) или протокол 1: отказ до запуска игры.
    for (client, why) in [
        (&["-game", "+exec"][..], "client.dll не знает -ghrender"),
        (
            &["-ghrender", "-ghrender_out"][..],
            "client.dll без -ghrender_segments (протокол 1)",
        ),
    ] {
        let s = Scenario::new(Game::default(), client, Duration::from_secs(75), false);
        let error = s.adapter.can_render(&s.item).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            ("GHRENDER_UNSUPPORTED", why)
        );
        let error = s
            .render(&json!({}), &fake_ffmpeg(), &|| false, &|_| {})
            .unwrap_err();
        assert_eq!(error.code, "GHRENDER_UNSUPPORTED");
        assert!(s.launches().is_empty(), "{why}");
        assert_restored(&s, why);
    }

    // Одиночная демка, плейлист вне demos/ мода, переименованная папка рана.
    let s = Scenario::new(Game::default(), &PROTOCOL_2, Duration::from_secs(75), false);
    assert!(s.adapter.can_render(&s.item).is_ok());
    // Как в самотесте 0.4.9: то же описание, другой вид или файл.
    let with_entry = |kind: &'static str, file: &Path| Described {
        entry: Entry {
            kind,
            files: vec![file.to_string_lossy().into_owned()],
            ..s.item.entry.clone()
        },
        ..s.item.clone()
    };
    let segment = s.mod_dir.join("demos").join("run1").join("segment001.dem");
    let demo = with_entry("demo", &segment);
    assert_eq!(
        s.adapter.can_render(&demo).unwrap_err().code,
        "RENDER_NOT_READY"
    );
    let outside = s.mod_dir.join("run.ghplaylist");
    assert_eq!(
        s.adapter
            .can_render(&with_entry("playlist", &outside))
            .unwrap_err()
            .code,
        "RENDER_NOT_READY"
    );
    let demos = s.mod_dir.join("demos");
    fs::rename(demos.join("run1"), demos.join("friend3")).unwrap();
    let renamed = describe_playlist(&demos.join("friend3").join("run.ghplaylist"), "friend3");
    assert_eq!(
        s.adapter.can_render(&renamed).unwrap_err().code,
        "PLAYLIST_PATH_ESCAPE"
    );
    assert_eq!(
        s.adapter.estimate_profile(&s.item, None, 60.0),
        ghosting::EstimateProfile {
            key: "ghosting-ghrender",
            launches: 1.0,
            segments: 3.0
        }
    );
}

#[test]
fn mod_without_journal_is_refused_without_fallback() {
    // Молчит, другой протокол (и 1), вышел без журнала: один запуск, без отката на startdemos.
    let cases = [
        (
            Game {
                silent: true,
                ..Game::default()
            },
            "Нет журнала ghrender.log",
        ),
        (
            Game {
                protocol: Some("GHRENDER 1".into()),
                ..Game::default()
            },
            "GHRENDER 1",
        ),
        (
            Game {
                protocol: Some("GHRENDER 9".into()),
                ..Game::default()
            },
            "GHRENDER 9",
        ),
        (
            Game {
                exit_silently: true,
                ..Game::default()
            },
            "Игра вышла без журнала (код 2)",
        ),
    ];
    for (game, message) in cases {
        let game = Game {
            journal: journal_049(),
            total_frames: 590,
            ..game
        };
        let s = Scenario::new(game, &PROTOCOL_2, Duration::from_secs(75), false);
        let s = Scenario {
            adapter: s
                .adapter
                .with_timeouts(Duration::from_millis(300), Duration::from_secs(75)),
            ..s
        };
        let error = s
            .render(&json!({}), &fake_ffmpeg(), &|| false, &|_| {})
            .unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            ("GHRENDER_UNSUPPORTED", message)
        );
        assert_eq!(s.launches().len(), 1, "{message}");
        assert_eq!(*s.game.resets.lock().unwrap(), vec![true], "{message}");
        assert_restored(&s, message);
        assert_eq!(
            s.store.lock().unwrap().get(ghosting::UNMUTE_PENDING),
            None,
            "{message}"
        );
    }
}

#[test]
fn cancel_mid_render_returns_everything() {
    let game = Game {
        journal: journal_049(),
        total_frames: 590,
        line_pause: Some(Duration::from_millis(40)),
        ..Game::default()
    };
    let s = Scenario::new(game, &PROTOCOL_2, Duration::from_secs(75), false);
    let started = SystemTime::now();
    let cancel = || started.elapsed().unwrap() > Duration::from_millis(150);
    let error = s
        .render(&json!({}), &fake_ffmpeg(), &cancel, &|_| {})
        .unwrap_err();
    assert_eq!(error.code, "CANCELLED");
    assert_restored(&s, "отмена");
}

// ---------------------------------------------------------------- несколько копий

const CODEC: [&str; 4] = ["-c:v", "h264_nvenc", "-pix_fmt", "yuv420p"];

/// Журналы копий для записей 1, 3 и 5 рана, как мод пишет их для `-ghrender_segments`: те же
/// кадры и события, что у одного запуска (`journal_049`), но от начала копии. Копии не с начала
/// получают и запись перед своими (`-ghrender_lead`): она без кадров и строк, а `kind` первой
/// своей — от неё.
fn part_journals() -> Vec<(String, Vec<String>, u32)> {
    let part = |arg: &str, lines: &[&str], frames: u32| {
        let mut journal = vec![format!(
            "JOB playlist=demos/run1/run.ghplaylist out=hlsr-render/x fps=60 width=8 height=4 keyshud=1 intact=0 segments={arg} lead={}",
            u8::from(arg.contains('-'))
        )];
        journal.extend(lines.iter().map(|line| (*line).to_owned()));
        journal.push(format!(
            "DONE frames={frames} segments=1 fps=60 audio=audio.wav samples=1 rate=44100 channels=2 blocks=1 data=intact"
        ));
        (arg.to_owned(), journal, frames)
    };
    vec![
        part(
            "1",
            &[
                "SEGMENT n=1 entry=1/5 frame=0 kind=start map=m1 start=0.000 end=3.000 timer=0.050 file=demos/run1/segment001.dem",
                "TIMER frame=0 event=start timer=0.000",
            ],
            177,
        ),
        part(
            "1-3",
            &[
                "SEGMENT n=1 entry=3/5 frame=0 kind=load map=m1 start=3.010 end=7.010 timer=3.060 file=demos/run1/segment003.dem",
            ],
            237,
        ),
        part(
            "3-5",
            &[
                "SEGMENT n=1 entry=5/5 frame=0 kind=map map=m2 start=7.020 end=10.000 timer=7.070 file=demos/run1/segment005.dem",
                "TIMER frame=174 event=finish timer=9.950",
            ],
            176,
        ),
    ]
}

fn parallel_game() -> Game {
    Game {
        parts: part_journals(),
        ..pipe_game(false)
    }
}

fn with_copies(s: Scenario, copies: usize) -> Scenario {
    Scenario {
        adapter: s.adapter.with_copies(copies),
        ..s
    }
}

fn arg_of(launch: &StartRequest, name: &str) -> Option<String> {
    let args = argv(&launch.command_line);
    let at = args.iter().position(|a| a == name)?;
    args.get(at + 1).cloned()
}

fn job_files(s: &Scenario) -> Vec<String> {
    let mut files: Vec<String> = fs::read_dir(&s.job_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    files
}

fn job_path(s: &Scenario, name: &str) -> String {
    s.job_dir.join(name).to_string_lossy().into_owned()
}

/// Кадры запуска FFmpeg, который пишет `file`.
fn frames_into(s: &Scenario, file: &str) -> Vec<u32> {
    let sink = s.sink.lock().unwrap();
    let at = sink
        .spawns
        .iter()
        .position(|spawn| strings(&spawn["args"]).last().map(String::as_str) == Some(file))
        .unwrap_or_else(|| panic!("нет FFmpeg для {file}"));
    sink.parts.get(at).cloned().unwrap_or_default()
}

/// Три копии по записи: материал тот же, что у одной копии; каждая копия — свой кусок, папка в
/// моде и труба; mute ни одна не сбрасывает, его снимает один беззвучный запуск после всех;
/// материал — списки concat частей, без склейки.
#[test]
fn parallel_matches_single_copy() {
    let run = |copies: usize| {
        let s = Scenario::new(
            Game {
                pipe_nv12: true,
                ..parallel_game()
            },
            &PIPE_CLIENT,
            Duration::from_secs(75),
            false,
        );
        let s = with_copies(s, copies);
        let fractions = Mutex::new(Vec::new());
        let material = s
            .render(
                &json!({"direct": CODEC}),
                &fake_ffmpeg(),
                &|| false,
                &|info| fractions.lock().unwrap().push(info.fraction),
            )
            .unwrap();
        (s, material, fractions.into_inner().unwrap())
    };
    let (one, single) = {
        let (s, material, _) = run(1);
        (s, material)
    };
    assert_eq!(one.launches().len(), 1);
    let (s, material, fractions) = run(3);
    // У копий свой замер скорости для оценки времени и списки частей вместо файлов; остальное —
    // как у одной.
    assert_eq!(material.profile.as_deref(), Some("ghosting-copies"));
    assert_eq!(single.profile.as_deref(), Some("ghosting-pipe"));
    assert_eq!(
        material.video,
        Source::Video(job_path(&s, "video.ffconcat"))
    );
    assert_eq!(material.audio, Some(job_path(&s, "audio.ffconcat")));
    assert!(material.listed && !single.listed);
    let same = Material {
        profile: single.profile.clone(),
        video: Source::Video(job_path(&s, "video.mp4")),
        audio: Some(job_path(&s, "audio.wav")),
        listed: false,
        ..material.clone()
    };
    assert_eq!(
        s.rel(&material_value(&same)),
        one.rel(&material_value(&single))
    );
    assert!(material.direct && single.direct);

    let launches = s.launches();
    assert_eq!(launches.len(), 4);
    for (k, segments) in ["1", "1-3", "3-5"].into_iter().enumerate() {
        let launch = &launches[k];
        // Запись-разгон — у копий не с начала.
        assert_eq!(
            argv(&launch.command_line).contains(&"-ghrender_lead".to_owned()),
            k > 0
        );
        let out = format!("hlsr-render/abcdef01/p{k}");
        assert_eq!(arg_of(launch, "-ghrender_out"), Some(out));
        assert_eq!(
            arg_of(launch, "-ghrender_segments").as_deref(),
            Some(segments)
        );
        assert!(arg_of(launch, "-ghrender_pipe").is_some());
        assert!(launch.unmute_all && launch.reset_command_line.is_empty() && !launch.reset_only);
        let total = [177, 237, 176][k];
        assert_eq!(
            frames_into(&s, &job_path(&s, &format!("video-{k}.mp4"))),
            (0..total).collect::<Vec<u32>>()
        );
    }
    let reset = &launches[3];
    assert!(reset.reset_only && !reset.mute);
    assert!(
        reset
            .command_line
            .contains("hlsr-render/abcdef01/reset.log")
    );
    assert_eq!(*s.game.resets.lock().unwrap(), [false, false, false]);
    assert_ne!(
        s.store
            .lock()
            .unwrap()
            .get(ghosting::UNMUTE_PENDING)
            .cloned(),
        Some(Value::Bool(true))
    );

    // Без склейки: FFmpeg — только кодировщики копий.
    assert_eq!(s.sink.lock().unwrap().spawns.len(), 3);
    let list = |kind: &str, ext: &str| {
        let mut text = "ffconcat version 1.0\n".to_owned();
        for (k, duration) in ["2.950000", "3.950000", "2.933333"].iter().enumerate() {
            text += &format!("file '{kind}-{k}.{ext}'\nduration {duration}\n");
        }
        text
    };
    for (kind, ext) in [("video", "mp4"), ("audio", "wav")] {
        let file = s.job_dir.join(format!("{kind}.ffconcat"));
        assert_eq!(fs::read_to_string(file).unwrap(), list(kind, ext));
    }
    // Части остаются (видео частей подставной FFmpeg не пишет).
    assert_eq!(
        job_files(&s),
        [
            "audio-0.wav",
            "audio-1.wav",
            "audio-2.wav",
            "audio.ffconcat",
            "video.ffconcat"
        ]
    );
    assert!(fractions.iter().any(|f| *f > 0.0));
    assert!(fractions.windows(2).all(|w| w[0] <= w[1]), "{fractions:?}");
    assert!(
        !s.logger
            .take()
            .iter()
            .any(|(_, message)| message.contains("не удался"))
    );
    assert_restored(&s, "копии");
}

/// Копия упала (`FAIL`): остальные закрываются без сброса mute, их остатки убираются, и задание
/// целиком идёт одной копией; её сброс снимает и mute копий.
#[test]
fn parallel_failure_falls_back() {
    let mut parts = part_journals();
    parts[1].1.truncate(2);
    parts[1].1.push("FAIL code=WRITE_FAILED frames=0".into());
    let s = Scenario::new(
        Game {
            parts,
            ..pipe_game(false)
        },
        &PIPE_CLIENT,
        Duration::from_secs(75),
        false,
    );
    let s = with_copies(s, 3);
    // Как будто части и списки уже были: откат их убирает.
    for name in ["video-1.mp4", "audio-0.wav", "video.ffconcat"] {
        fs::write(s.job_dir.join(name), b"part").unwrap();
    }
    let material = s
        .render(
            &json!({"direct": CODEC}),
            &fake_ffmpeg(),
            &|| false,
            &|_| {},
        )
        .unwrap();
    let launches = s.launches();
    assert_eq!(launches.len(), 4);
    let last = &launches[3];
    assert_eq!(
        arg_of(last, "-ghrender_out").as_deref(),
        Some("hlsr-render/abcdef01")
    );
    assert_eq!(arg_of(last, "-ghrender_segments"), None);
    assert!(last.unmute_all && !last.reset_command_line.is_empty() && !last.reset_only);
    assert_eq!(*s.game.resets.lock().unwrap(), [false, false, false, true]);
    assert_eq!(material.video, Source::Video(job_path(&s, "video.mp4")));
    assert!(material.direct && !material.listed);
    assert_eq!(material.frames, Some(590.0));
    assert_eq!(
        frames_into(&s, &job_path(&s, "video.mp4")),
        (0..590).collect::<Vec<u32>>()
    );
    // Ни частей, ни списков (видео одной копии подставной FFmpeg не пишет).
    assert_eq!(job_files(&s), ["audio.wav"]);
    assert!(s.logger.take().iter().any(|(_, message)| message
        == "[demo] Ghosting -ghrender: параллельный рендер не удался (RENDER_FAILED: FAIL code=WRITE_FAILED frames=0) — повторяю одной копией"));
    assert_restored(&s, "откат на одну копию");
}

/// У одной копии NV12 не сошёлся, она шлёт BGRX: части с разными метками цвета список не
/// склеит — задание идёт одной копией.
#[test]
fn parallel_mixed_formats_fall_back() {
    let s = Scenario::new(
        Game {
            pipe_nv12: true,
            nv12_off: Some("1-3".into()),
            ..parallel_game()
        },
        &PIPE_CLIENT,
        Duration::from_secs(75),
        false,
    );
    let s = with_copies(s, 3);
    let material = s
        .render(
            &json!({"direct": CODEC}),
            &fake_ffmpeg(),
            &|| false,
            &|_| {},
        )
        .unwrap();
    // Копии дошли до конца: три копии, их сброс mute и одна копия заново.
    assert_eq!(s.launches().len(), 5);
    assert!(material.direct && !material.listed);
    assert_eq!(material.frames, Some(590.0));
    assert!(s.logger.take().iter().any(|(_, message)| message
        == "[demo] Ghosting -ghrender: параллельный рендер не удался (RENDER_FAILED: Копии дали кадры в разном формате) — повторяю одной копией"));
}

#[test]
fn parallel_cancel_stops_all() {
    let game = Game {
        line_pause: Some(Duration::from_millis(80)),
        ..parallel_game()
    };
    let s = with_copies(
        Scenario::new(game, &PIPE_CLIENT, Duration::from_secs(75), false),
        3,
    );
    // Отмена, когда все три копии уже играют.
    let cancel = || s.game.launches.lock().unwrap().len() >= 3;
    let error = s
        .render(&json!({"direct": CODEC}), &fake_ffmpeg(), &cancel, &|_| {})
        .unwrap_err();
    assert_eq!(error.code, "CANCELLED");
    let launches = s.launches();
    assert_eq!(launches.len(), 4);
    assert!(launches[3].reset_only);
    assert_eq!(*s.game.resets.lock().unwrap(), [false, false, false]);
    assert_ne!(
        s.store
            .lock()
            .unwrap()
            .get(ghosting::UNMUTE_PENDING)
            .cloned(),
        Some(Value::Bool(true))
    );
    assert_restored(&s, "отмена копий");
}

/// Копии — только трубой в итоговый кодировщик и с записью-разгоном: старый мод без трубы или без
/// `-ghrender_lead`, промежуточное видео — одна копия.
#[test]
fn parallel_needs_pipe() {
    for (client, options) in [
        (&PROTOCOL_2[..], json!({"direct": CODEC})),
        (&PIPE_CLIENT[..4], json!({"direct": CODEC})),
        (&PIPE_CLIENT[..], json!({})),
    ] {
        let s = with_copies(
            Scenario::new(parallel_game(), client, Duration::from_secs(75), false),
            3,
        );
        let material = s
            .render(&options, &fake_ffmpeg(), &|| false, &|_| {})
            .unwrap();
        let launches = s.launches();
        assert_eq!(launches.len(), 1, "{options}");
        assert_eq!(
            arg_of(&launches[0], "-ghrender_out").as_deref(),
            Some("hlsr-render/abcdef01")
        );
        assert_eq!(material.frames, Some(590.0));
        assert_restored(&s, "одна копия");
    }
}

#[test]
fn split_even_shifted_joined() {
    let split = |frames: &[f64], parts: usize| -> Vec<(usize, usize)> {
        ghrender::split_even(frames, parts)
            .into_iter()
            .map(|span| (span.start, span.end))
            .collect()
    };
    assert_eq!(split(&[177.0, 237.0, 176.0], 3), [(0, 1), (1, 2), (2, 3)]);
    assert_eq!(split(&[10.0, 1000.0, 10.0], 2), [(0, 2), (2, 3)]);
    assert_eq!(split(&[1000.0, 1.0, 1.0], 3), [(0, 1), (1, 2), (2, 3)]);
    assert_eq!(split(&[5.0; 10], 3), [(0, 4), (4, 7), (7, 10)]);
    assert_eq!(split(&[1.0, 2.0], 5), [(0, 1), (1, 2)]);
    assert_eq!(split(&[7.0], 3), [(0, 1)]);
    assert!(split(&[], 3).is_empty());

    let line = |text: &str| ghrender::parse_line(text).unwrap().fields;
    assert_eq!(
        ghrender::shifted(
            &[
                line("TIMER frame=4 event=finish"),
                line("X frame=none"),
                line("X a=1")
            ],
            177.0
        ),
        [
            line("TIMER frame=181 event=finish"),
            line("X frame=none"),
            line("X a=1")
        ]
    );
    let parts: Vec<Vec<Fields>> = part_journals()
        .iter()
        .map(|(_, journal, _)| {
            journal
                .iter()
                .filter(|text| text.starts_with("SEGMENT"))
                .map(|text| line(text))
                .collect()
        })
        .collect();
    let joined = ghrender::joined(&[(&parts[0], 0.0), (&parts[1], 177.0), (&parts[2], 414.0)]);
    let got: Vec<(&str, &str)> = joined
        .iter()
        .map(|line| (line.get("frame").unwrap(), line.get("kind").unwrap()))
        .collect();
    assert_eq!(got, [("0", "start"), ("177", "load"), ("414", "map")]);
}

#[test]
fn copies_by_hardware_and_length() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let ten_minutes = 60.0 * 600.0;
    let copies = |forced, hw, cpus, ram, frames, picked| {
        ghosting::copies_for(forced, hw, cpus, ram, frames, 60.0, picked)
    };
    // Вручную — без правил железа и длины, не больше записей.
    assert_eq!(copies(Some(3), false, 1, None, 1.0, 2), 2);
    assert_eq!(copies(Some(0), true, 32, Some(64 * GIB), ten_minutes, 9), 1);
    // Без кодировщика видеокарты — одна.
    assert_eq!(copies(None, false, 32, Some(64 * GIB), ten_minutes, 9), 1);
    assert_eq!(copies(None, true, 32, Some(64 * GIB), ten_minutes, 9), 3);
    assert_eq!(copies(None, true, 12, Some(64 * GIB), ten_minutes, 9), 2);
    assert_eq!(copies(None, true, 5, Some(64 * GIB), ten_minutes, 9), 1);
    assert_eq!(copies(None, true, 32, Some(7 * GIB), ten_minutes, 9), 2);
    assert_eq!(copies(None, true, 32, None, ten_minutes, 9), 1);
    // Видео по 2 минуты на копию: 250 с — две, 200 с — одна.
    assert_eq!(copies(None, true, 32, Some(64 * GIB), 60.0 * 250.0, 9), 2);
    assert_eq!(copies(None, true, 32, Some(64 * GIB), 60.0 * 200.0, 9), 1);
    assert_eq!(copies(None, true, 32, Some(64 * GIB), ten_minutes, 2), 2);
}

/// Папка с ffmpeg: подмена `HLSR_DEMO_FFMPEG` или PATH (как `tests/ffmpeg_job.rs`).
fn ffmpeg_dir() -> Option<PathBuf> {
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(dir) = std::env::var_os("HLSR_DEMO_FFMPEG").map(PathBuf::from) {
        let dir = if dir.is_file() {
            dir.parent()?.to_path_buf()
        } else {
            dir
        };
        return dir.join(exe).is_file().then_some(dir);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).find(|dir| dir.join(exe).is_file())
}

#[test]
fn real_ffmpeg_takes_game_frames() {
    let Some(dir) = ffmpeg_dir() else {
        eprintln!("ПРОПУЩЕНО: нет FFmpeg — задайте HLSR_DEMO_FFMPEG или положите ffmpeg в PATH");
        return;
    };
    let exe = |name: &str| {
        dir.join(if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_owned()
        })
    };
    let game = Game {
        journal: journal_049(),
        total_frames: 590,
        ..Game::default()
    };
    let s = Scenario::new(game, &PROTOCOL_2, Duration::from_secs(75), true);
    let located = Located {
        ffmpeg: exe("ffmpeg"),
        ffprobe: exe("ffprobe"),
        source: "path",
    };
    let material = s.render(&json!({}), &located, &|| false, &|_| {}).unwrap();
    let Source::Video(video) = &material.video else {
        panic!("кадры вместо видео");
    };
    let probe = std::process::Command::new(&located.ffprobe)
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
        ])
        .args([
            "stream=nb_read_frames,width,height,codec_name",
            "-of",
            "json",
            video,
        ])
        .output()
        .unwrap();
    let info: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let stream = &info["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(
        (stream["width"].as_u64(), stream["height"].as_u64()),
        (Some(8), Some(4))
    );
    assert_eq!(stream["nb_read_frames"], "590");
    assert_eq!(
        material.audio.as_deref().map(Path::new).map(Path::exists),
        Some(true)
    );
    assert_restored(&s, "настоящий FFmpeg");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_ghosting_uses_hl2_linux_client_so_and_xvfb_without_registry() {
    use hlsr_demo::game_render::WinRegistry;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let install = dir.join("game");
    let mod_dir = install.join("ghostingmod");
    fs::create_dir_all(mod_dir.join("bin")).unwrap();
    fs::write(install.join("hl2_linux"), b"ELF").unwrap();
    let mut client = Vec::new();
    for s in PROTOCOL_2 {
        client.extend_from_slice(s.as_bytes());
        client.push(0);
    }
    fs::write(mod_dir.join("bin").join("client.so"), client).unwrap();
    let segments: Vec<Value> = RUN_DURATIONS
        .iter()
        .enumerate()
        .map(|(i, d)| json!({"map": if i < 4 { "m1" } else { "m2" }, "duration": d}))
        .collect();
    let playlist =
        common::write_ghosting_run(&mod_dir.join("demos"), "run1", &json!(segments), &json!({}));
    let item = describe_playlist(&playlist, "run1");
    let jobs_root = dir.join("jobs");
    let job_dir = jobs_root.join("11223344aabbccdd");
    fs::create_dir_all(&job_dir).unwrap();

    let game = Arc::new(Game {
        mod_dir: mod_dir.clone(),
        journal: vec![
            "SEGMENT n=1 entry=1/5 frame=0 kind=start map=m1 start=0.000 end=2.000 timer=0.000 tick=1".into(),
            "DONE frames=60 segments=1 fps=60 audio=audio.wav data=intact".into(),
        ],
        total_frames: 60,
        ..Game::default()
    });
    let factory_game = game.clone();
    let found = install.clone();
    let ports = Ports {
        windows: false,
        jobs_root: Some(jobs_root),
        store: None,
        logger: Arc::new(MemoryLogger::default()),
        // WinRegistry падает на Linux при любом вызове — проверяем, что реестр не трогают.
        registry: Box::new(WinRegistry::current_user()),
        inspector: Box::new(NoProcesses),
        install_path: Box::new(move || Some(found.clone())),
        game_running: Box::new(|_| false),
        game_busy: Box::new(|| false),
        steam_status: Box::new(|| SteamStatus {
            ok: true,
            code: None,
        }),
        screen_size: Box::new(|| Some((3840, 2160))),
        host_factory: Box::new(move || {
            Box::new(FakeHost {
                game: factory_game.clone(),
                shared: Arc::new(Shared::default()),
                thread: None,
                reset_only: false,
                stopped: false,
                pending: None,
                audio_reset: None,
            }) as Box<dyn Host>
        }),
    };
    let sink = Arc::new(Mutex::new(Sink::default()));
    let spawn_sink = sink.clone();
    let adapter = GhostingAdapter::new(ports, Arc::new(Plenty))
        .with_timeouts(Duration::from_secs(3), Duration::from_secs(75))
        .with_encoder(Box::new(move |_exe: &Path, _args: &[String]| {
            Ok(Box::new(FakeEncoder(spawn_sink.clone(), 0)) as Box<dyn Encoder>)
        }));

    assert!(adapter.can_render(&item).is_ok());

    let request = RenderRequest {
        item: &item,
        range: Range {
            from: 0.0,
            to: item.duration.unwrap(),
        },
        width: 8,
        height: 4,
        fps: 60,
        audio: true,
        keyhud: true,
        integrity: false,
        hud: true,
        own_config: true,
        own_hud: true,
        music: true,
        job_dir: &job_dir,
        ffmpeg: &fake_ffmpeg(),
        cancel: &|| false,
        on_progress: &|_| {},
        direct: None,
    };
    let material = adapter.render(&request).unwrap();
    assert!(material.frames.unwrap_or(0.0) > 0.0);

    let launches = game.launches.lock().unwrap();
    assert_eq!(launches.len(), 1);
    let req = &launches[0];
    assert_eq!(req.exe, install.join("hl2_linux"));
    assert_eq!(req.virtual_screen, Some((8, 4)));
    assert!(!req.mute);
    assert!(req.args.iter().any(|a| a == "-ghrender"));
    let env = req.env.as_ref().expect("Linux env");
    assert!(
        env.iter()
            .any(|(k, v)| k == "SDL_AUDIODRIVER" && v == "dummy")
    );
    assert!(env.iter().any(|(k, v)| k == "SteamAppId" && v == "243730"));
    assert!(
        env.iter()
            .any(|(k, v)| k == "LD_LIBRARY_PATH" && v.contains("compat32"))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_render_host_runs_in_xvfb_and_stops_cleanly() {
    use hlsr_demo::render_host::{RenderHost, has_xvfb};

    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("env.txt");
    let mut host = RenderHost::new(Arc::new(MemoryLogger::default()));
    let pid = host
        .start(&StartRequest {
            exe: PathBuf::from("/bin/sh"),
            cwd: temp.path().to_path_buf(),
            args: vec![
                "-c".into(),
                format!(
                    "printf 'DISPLAY=%s\\nWAYLAND=%s\\n' \"$DISPLAY\" \"$WAYLAND_DISPLAY\" > '{}'",
                    marker.display()
                ),
            ],
            virtual_screen: Some((640, 480)),
            env: Some(vec![
                ("PATH".into(), std::env::var("PATH").unwrap_or_default()),
                ("WAYLAND_DISPLAY".into(), "wayland-should-be-removed".into()),
            ]),
            ..Default::default()
        })
        .unwrap();
    assert!(pid > 0);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while host.exit_code().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(host.exit_code(), Some(0));
    host.stop(true);
    assert_eq!(host.pending(), Some(false));
    let recorded = fs::read_to_string(&marker).unwrap();
    if has_xvfb() {
        assert!(recorded.contains("DISPLAY=:"), "{recorded}");
        assert!(recorded.contains("WAYLAND=\n"), "{recorded}");
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "live local hl2_linux + ffmpeg end-to-end render test"]
fn linux_live_hl2_linux_ghosting_preview_e2e() {
    use hlsr_demo::game_render::WinRegistry;
    use hlsr_demo::render_host::RenderHost;

    let install = std::env::var_os("HLSR_LIVE_GHOSTING_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").expect("HOME env"))
                .join("Games/HLSR/Games/ghosting-renewed-linux")
        });
    let playlist = install.join("ghostingmod/demos/myrun1/run.ghplaylist");
    let item = describe_playlist(&playlist, "myrun1");
    let temp = tempfile::tempdir().unwrap();
    let jobs_root = temp.path().join("jobs");
    let job_dir = jobs_root.join("live0001");
    fs::create_dir_all(&job_dir).unwrap();
    let logger = Arc::new(MemoryLogger::default());
    let host_logger = logger.clone();
    let found = install.clone();
    let ports = Ports {
        windows: false,
        jobs_root: Some(jobs_root),
        store: None,
        logger: logger.clone(),
        registry: Box::new(WinRegistry::current_user()),
        inspector: Box::new(NoProcesses),
        install_path: Box::new(move || Some(found.clone())),
        game_running: Box::new(|_| false),
        game_busy: Box::new(|| false),
        steam_status: Box::new(|| SteamStatus {
            ok: true,
            code: None,
        }),
        screen_size: Box::new(|| Some((3840, 2160))),
        host_factory: Box::new(move || Box::new(RenderHost::new(host_logger.clone()))),
    };
    let adapter = GhostingAdapter::new(ports, Arc::new(Plenty));
    adapter.can_render(&item).expect("can_render on Linux");

    let located = Located {
        ffmpeg: PathBuf::from("ffmpeg"),
        ffprobe: PathBuf::from("ffprobe"),
        source: "path",
    };
    let request = RenderRequest {
        item: &item,
        range: Range { from: 0.0, to: 1.5 },
        width: 1280,
        height: 720,
        fps: 30,
        audio: true,
        keyhud: true,
        integrity: false,
        hud: true,
        own_config: true,
        own_hud: true,
        music: true,
        job_dir: &job_dir,
        ffmpeg: &located,
        cancel: &|| false,
        on_progress: &|_| {},
        direct: None,
    };
    let material = adapter.render(&request).expect("live Linux render");
    let Source::Video(video) = &material.video else {
        panic!("expected video");
    };
    let probe = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,nb_frames",
            "-of",
            "json",
            video,
        ])
        .output()
        .unwrap();
    let info: Value = serde_json::from_slice(&probe.stdout).unwrap();
    println!("LIVE LINUX VIDEO PROBE: {info}");
    assert_eq!(info["streams"][0]["codec_name"], "h264");
    assert_eq!(info["streams"][0]["width"], 1280);
    assert_eq!(info["streams"][0]["height"], 720);
    assert!(
        material
            .audio
            .as_deref()
            .map(Path::new)
            .is_some_and(Path::exists)
    );
}

/// Живой экспорт на Windows: настоящая игра на скрытом столе помощника, FFmpeg и всё задание
/// ([`hlsr_demo::jobs::run_job`]) — рендер, итог, проверка ffprobe. Игре нужен Steam.
/// `HLSR_LIVE_GHOSTING_DIR` — папка игры, `HLSR_LIVE_PLAYLIST` — плейлист рана из `demos/` мода,
/// `HLSR_LIVE_FFMPEG_DIR` — папка FFmpeg, `HLSR_LIVE_OUT` — куда положить видео и `result.json`
/// (итог, замер, журнал); по желанию `HLSR_LIVE_HEIGHT`, `HLSR_LIVE_FPS`, `HLSR_LIVE_FROM`,
/// `HLSR_LIVE_TO` (секунды), `HLSR_LIVE_ENCODER` (кодировщик FFmpeg) и `HLSR_LIVE_COPIES` (копий
/// игры разом).
#[cfg(windows)]
#[test]
#[ignore = "живая игра Ghosting и FFmpeg: рендер и экспорт целиком"]
fn windows_live_ghosting_export_e2e() {
    use hlsr_demo::game_render::WinRegistry;
    use hlsr_demo::jobs::{self, JobKind, JobOptions};
    use hlsr_demo::planner::{self, PlanOptions};
    use hlsr_demo::render_host::RenderHost;

    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("нет {name}"));
    let number = |name: &str, default: f64| {
        std::env::var(name)
            .ok()
            .map_or(default, |value| value.parse().unwrap())
    };
    let install = PathBuf::from(var("HLSR_LIVE_GHOSTING_DIR"));
    let tools = PathBuf::from(var("HLSR_LIVE_FFMPEG_DIR"));
    let out = PathBuf::from(var("HLSR_LIVE_OUT"));
    let encoder = std::env::var("HLSR_LIVE_ENCODER").unwrap_or_else(|_| "h264_nvenc".to_owned());
    let item = describe_playlist(Path::new(&var("HLSR_LIVE_PLAYLIST")), "live");
    // HLSR_LIVE_PRESET, HLSR_LIVE_MAX_BITRATE; HLSR_LIVE_MUSIC=0 и HLSR_LIVE_OWN_CONFIG=0 — выключить.
    let off = |name: &str| std::env::var(name).is_ok_and(|value| value == "0");
    let raw = json!({
        "preset": std::env::var("HLSR_LIVE_PRESET").unwrap_or_else(|_| "quality".to_owned()),
        "maxBitrate": number("HLSR_LIVE_MAX_BITRATE", 0.0),
        "music": !off("HLSR_LIVE_MUSIC"),
        "ownConfig": !off("HLSR_LIVE_OWN_CONFIG"),
        "height": number("HLSR_LIVE_HEIGHT", 720.0),
        "fps": number("HLSR_LIVE_FPS", 60.0),
        "encoder": if encoder == "libx264" { "cpu" } else { "gpu" },
        "range": {
            "from": number("HLSR_LIVE_FROM", 0.0),
            "to": number("HLSR_LIVE_TO", item.duration.unwrap()),
        },
    });
    let settings = planner::normalize_settings(&raw, item.duration, false).unwrap();
    let plan = planner::plan_export(
        &settings,
        &PlanOptions {
            encoder: Some(encoder),
            output_duration: (settings.range.to - settings.range.from) / settings.speed,
            limit_bytes: None,
            warnings: Vec::new(),
        },
    )
    .unwrap();
    let jobs_root = out.join("jobs");
    let logger = Arc::new(MemoryLogger::default());
    let host_logger = logger.clone();
    let found = install.clone();
    let ports = Ports {
        windows: true,
        jobs_root: Some(jobs_root.clone()),
        store: None,
        logger: logger.clone(),
        registry: Box::new(WinRegistry::current_user()),
        inspector: Box::new(NoProcesses),
        install_path: Box::new(move || Some(found.clone())),
        game_running: Box::new(|_| false),
        game_busy: Box::new(|| false),
        steam_status: Box::new(|| SteamStatus {
            ok: true,
            code: None,
        }),
        screen_size: Box::new(|| Some((3840, 2160))),
        host_factory: Box::new(move || Box::new(RenderHost::new(host_logger.clone()))),
    };
    let mut adapter = GhostingAdapter::new(ports, Arc::new(Plenty));
    // HLSR_LIVE_COPIES: столько копий игры разом вместо выбора по железу.
    if let Ok(copies) = std::env::var("HLSR_LIVE_COPIES") {
        adapter = adapter.with_copies(copies.parse().unwrap());
    }
    let located = Located {
        ffmpeg: tools.join("ffmpeg.exe"),
        ffprobe: tools.join("ffprobe.exe"),
        source: "env",
    };
    // HLSR_LIVE_BREAK_PIPE: занять трубу раньше игры — она получит отказ (PIPE_FAILED open),
    // и лаунчер должен перейти на файлы кадров.
    if std::env::var_os("HLSR_LIVE_BREAK_PIPE").is_some() {
        thread::spawn(|| {
            loop {
                let pipe = fs::read_dir(r"\\.\pipe\").ok().and_then(|dir| {
                    dir.flatten().map(|entry| entry.path()).find(|path| {
                        path.file_name()
                            .is_some_and(|name| name.to_string_lossy().starts_with("hlsr-render-"))
                    })
                });
                if let Some(file) =
                    pipe.and_then(|path| fs::OpenOptions::new().write(true).open(path).ok())
                {
                    thread::sleep(Duration::from_secs(3600));
                    drop(file);
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
    }
    // HLSR_LIVE_CANCEL_AFTER: отмена задания через столько секунд.
    let cancel_after = std::env::var("HLSR_LIVE_CANCEL_AFTER")
        .ok()
        .map(|value| value.parse::<f64>().unwrap());
    let started = std::time::Instant::now();
    let cancel = || cancel_after.is_some_and(|after| started.elapsed().as_secs_f64() > after);
    let outcome = adapter.can_render(&item).and_then(|()| {
        jobs::run_job(&JobOptions {
            id: "live0001",
            kind: JobKind::Export,
            item: &item,
            adapter: &adapter,
            settings: &settings,
            plan: &plan,
            root: &jobs_root,
            output_dir: Some(&out.join("Videos")),
            extra_markers: &[],
            ffmpeg: &located,
            cancel: &cancel,
            on_progress: None,
            on_spawn: None,
            logger: Some(&*logger),
            run_fn: None,
            ffprobe_fn: None,
        })
    });
    let logs: Vec<Value> = logger
        .take()
        .into_iter()
        .map(|(level, message)| json!([level, message]))
        .collect();
    let report = match &outcome {
        Ok(result) => json!({
            "file": result.file.to_string_lossy(),
            "size": result.size,
            "encoder": result.encoder,
            "stats": result.stats.to_value(),
        }),
        Err(error) => json!({"error": error_value(error)}),
    };
    let report = json!({
        "settings": settings.to_value(),
        "seconds": started.elapsed().as_secs_f64(),
        "result": report,
        "logs": logs,
    });
    fs::create_dir_all(&out).unwrap();
    fs::write(
        out.join("result.json"),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
    outcome.expect("живой экспорт");
}

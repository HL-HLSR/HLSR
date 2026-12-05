//! Детект и захват нативного Linux-порта LiveSplit (`LiveSplitLinux`, Avalonia + SkiaSharp).
//!
//! Под Wayland сторонний процесс не может снять чужое окно без портала скринкаста, поэтому
//! `LiveSplitLinux` публикует отрендеренный кадр BGRX в общую память
//! (`/dev/shm/hlsr-livesplit-frame-<uid>`, формат `HLS2` с seqlock и UTC-метками времени).
//! Когда читателей нет, LiveSplitLinux ничего не рендерит; чтение или запись `read_ms` будит его
//! на следующем тике (~16 мс). Если запущена старая сборка LiveSplitLinux без публикации кадров,
//! процесс всё равно распознаётся по `/proc`, и лаунчер честно возвращает `no-window` вместо
//! `not-running`.

use crate::livesplit_overlay::{MAX_SIDE, Snapshot};
use hlsr_delivery::environment::Environment;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Переменная окружения с путём к файлу общей памяти нативного LiveSplit (для тестов и ручной настройки).
pub const NATIVE_FRAME_ENV: &str = "HLSR_LIVESPLIT_NATIVE_FRAME";
/// Имя файла в папке данных оверлея игры, из которого Wine/Proton-прокси узнаёт путь к кадру LiveSplitLinux.
pub const NATIVE_FRAME_SIDECAR: &str = "native-frame.path";
/// Заголовок общей памяти нативного LiveSplit (`"HLS2"` LE).
pub const NATIVE_FRAME_MAGIC: u32 = 0x3253_4C48;
/// Размер заголовка перед массивом пикселей BGRX.
pub const NATIVE_HEADER_BYTES: usize = 64;
/// Порог свежести кадра, мс.
pub const NATIVE_FRAME_STALE_MS: u64 = 2000;
/// Сколько ждать свежего кадра после пробуждения спящего издателя.
pub const NATIVE_FRAME_WAIT: Duration = Duration::from_millis(350);

const OFFSET_READ_MS: u64 = 24;
const POLL_STEP: Duration = Duration::from_millis(15);

/// Итог попытки снять нативный Linux LiveSplit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeCaptureResult {
    /// Снимок получен.
    Ok(Snapshot),
    /// Процесс нативного LiveSplit запущен, но кадра нет (старая сборка или окно ещё не готово).
    NoWindow,
    /// Нативный LiveSplit не запущен.
    NotRunning,
}

#[derive(Debug, Clone, Copy)]
struct NativeHeader {
    magic: u32,
    seq: u32,
    width: u32,
    height: u32,
    write_ms: u64,
    _read_ms: u64,
    pid: u32,
    format: u32,
}

impl NativeHeader {
    fn parse(bytes: &[u8; NATIVE_HEADER_BYTES]) -> NativeHeader {
        let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
        NativeHeader {
            magic: u32_at(0),
            seq: u32_at(4),
            width: u32_at(8),
            height: u32_at(12),
            write_ms: u64_at(16),
            _read_ms: u64_at(24),
            pid: u32_at(32),
            format: u32_at(36),
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Путь к общему кадру нативного LiveSplit для текущего пользователя (или из `env`).
pub fn native_frame_path(env: Option<&Environment>) -> PathBuf {
    if let Some(value) = env
        .and_then(|env| env.var(NATIVE_FRAME_ENV))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return PathBuf::from(value);
    }
    if env.is_none()
        && let Some(value) = std::env::var_os(NATIVE_FRAME_ENV)
        && !value.is_empty()
    {
        return PathBuf::from(value);
    }
    #[cfg(unix)]
    let uid = rustix::process::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 0_u32;

    let shm = Path::new("/dev/shm");
    let base = if shm.is_dir() {
        shm.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    base.join(format!("hlsr-livesplit-frame-{uid}"))
}

fn basename(raw: &str) -> &str {
    raw.rsplit(['/', '\\']).next().unwrap_or(raw)
}

fn is_wine_or_windows_exe(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".exe")
        || lower.starts_with("wine")
        || lower.contains("proton")
        || lower.contains("wineserver")
}

fn is_dotnet_livesplit_arg(arg: &str) -> bool {
    let name = basename(arg).to_ascii_lowercase();
    name == "livesplit.dll" || name == "livesplit.linux.ui.dll"
}

/// Опознаёт нативный процесс `LiveSplitLinux` по `comm`, `cmdline` и `exe`, не путая его с
/// Windows-версией `LiveSplit.exe` под Wine/Proton.
pub fn is_native_livesplit_process(
    comm: Option<&str>,
    cmdline: Option<&[u8]>,
    exe: Option<&Path>,
) -> bool {
    let comm_trimmed = comm.map(str::trim).filter(|s| !s.is_empty());
    if comm_trimmed.is_some_and(is_wine_or_windows_exe) {
        return false;
    }

    let args: Vec<String> = cmdline
        .map(|raw| {
            raw.split(|&b| b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect()
        })
        .unwrap_or_default();

    if let Some(first) = args.first() {
        let first_base = basename(first);
        if is_wine_or_windows_exe(first_base) {
            return false;
        }
        if first_base.eq_ignore_ascii_case("livesplit") {
            return true;
        }
        if first_base.eq_ignore_ascii_case("dotnet")
            && args.iter().skip(1).any(|arg| is_dotnet_livesplit_arg(arg))
        {
            return true;
        }
    }

    if let Some(exe_name) = exe
        .and_then(|path| path.file_name())
        .and_then(|s| s.to_str())
    {
        if is_wine_or_windows_exe(exe_name) {
            return false;
        }
        if exe_name.eq_ignore_ascii_case("livesplit") {
            return true;
        }
        if exe_name.eq_ignore_ascii_case("dotnet")
            && args.iter().skip(1).any(|arg| is_dotnet_livesplit_arg(arg))
        {
            return true;
        }
    }

    args.is_empty()
        && exe.is_none()
        && comm_trimmed.is_some_and(|name| name.eq_ignore_ascii_case("livesplit"))
}

/// Запущен ли нативный Linux-процесс `LiveSplitLinux` в дереве `/proc`.
pub fn is_native_livesplit_running_at(proc_root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return false;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(pid) = name.to_str() else { continue };
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        let comm = std::fs::read(dir.join("comm"))
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        let cmdline = std::fs::read(dir.join("cmdline")).ok();
        let exe = std::fs::read_link(dir.join("exe")).ok();
        if is_native_livesplit_process(comm.as_deref(), cmdline.as_deref(), exe.as_deref()) {
            return true;
        }
    }
    false
}

fn pid_alive(proc_root: &Path, pid: u32) -> bool {
    pid > 0 && proc_root.join(pid.to_string()).is_dir()
}

fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.read_exact_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut handle = file;
        handle.seek(SeekFrom::Start(offset))?;
        handle.read_exact(buf)
    }
}

fn write_all_at(file: &File, offset: u64, buf: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.write_all_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let mut handle = file;
        handle.seek(SeekFrom::Start(offset))?;
        handle.write_all(buf)
    }
}

fn read_header(file: &File) -> Option<NativeHeader> {
    let mut raw = [0_u8; NATIVE_HEADER_BYTES];
    read_exact_at(file, 0, &mut raw).ok()?;
    Some(NativeHeader::parse(&raw))
}

fn read_consistent_frame(
    file: &File,
    proc_root: &Path,
    max_age_ms: Option<u64>,
) -> Option<Snapshot> {
    for _ in 0..4 {
        let header = read_header(file)?;
        if header.magic != NATIVE_FRAME_MAGIC || header.format != 0 {
            return None;
        }
        if (header.seq & 1) != 0 {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if !pid_alive(proc_root, header.pid) {
            return None;
        }
        if header.width < 16
            || header.height < 16
            || header.width > MAX_SIDE
            || header.height > MAX_SIDE
        {
            return None;
        }
        if header.write_ms == 0 {
            return None;
        }
        if let Some(limit) = max_age_ms {
            let now = now_unix_ms();
            if now.saturating_sub(header.write_ms) > limit {
                return None;
            }
        }
        let byte_len = usize::try_from(
            u64::from(header.width)
                .checked_mul(u64::from(header.height))?
                .checked_mul(4)?,
        )
        .ok()?;
        let mut pixels = vec![0_u8; byte_len];
        read_exact_at(file, NATIVE_HEADER_BYTES as u64, &mut pixels).ok()?;

        // Проверяем seqlock: пока мы читали пиксели, писатель не начал новый кадр.
        let mut check = [0_u8; 8];
        read_exact_at(file, 0, &mut check).ok()?;
        let magic2 = u32::from_le_bytes(check[0..4].try_into().unwrap());
        let seq2 = u32::from_le_bytes(check[4..8].try_into().unwrap());
        if magic2 == NATIVE_FRAME_MAGIC && seq2 == header.seq {
            return Some(Snapshot {
                width: header.width,
                height: header.height,
                pixels,
            });
        }
    }
    None
}

/// Читает свежий кадр из общей памяти нативного LiveSplitLinux (с пробуждением издателя через `read_ms`).
pub fn capture_native_at(
    frame_path: &Path,
    proc_root: &Path,
    wait: Duration,
) -> NativeCaptureResult {
    let running_in_proc = || is_native_livesplit_running_at(proc_root);

    let (file, writable) = match OpenOptions::new().read(true).write(true).open(frame_path) {
        Ok(file) => (file, true),
        Err(_) => match File::open(frame_path) {
            Ok(file) => (file, false),
            Err(_) => {
                return if running_in_proc() {
                    NativeCaptureResult::NoWindow
                } else {
                    NativeCaptureResult::NotRunning
                };
            }
        },
    };

    let Some(initial) = read_header(&file) else {
        return if running_in_proc() {
            NativeCaptureResult::NoWindow
        } else {
            NativeCaptureResult::NotRunning
        };
    };

    let publisher_alive = initial.magic == NATIVE_FRAME_MAGIC && pid_alive(proc_root, initial.pid);
    if !publisher_alive {
        return if running_in_proc() {
            NativeCaptureResult::NoWindow
        } else {
            NativeCaptureResult::NotRunning
        };
    }

    // Отмечаем время чтения: если LiveSplitLinux спал без читателей, он отрендерит свежий кадр
    // на ближайшем тике (~16 мс).
    if writable {
        let now = now_unix_ms();
        let _ = write_all_at(&file, OFFSET_READ_MS, &now.to_le_bytes());
    }

    let deadline = Instant::now() + wait;
    loop {
        if let Some(snapshot) = read_consistent_frame(&file, proc_root, Some(NATIVE_FRAME_STALE_MS))
        {
            return NativeCaptureResult::Ok(snapshot);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_STEP);
    }

    // Издатель жив и успел отрендерить хотя бы стартовый кадр (например, окно приостановлено):
    // отдаём последний целый кадр вместо ложного `no-window`.
    if let Some(snapshot) = read_consistent_frame(&file, proc_root, None) {
        return NativeCaptureResult::Ok(snapshot);
    }

    if publisher_alive || running_in_proc() {
        NativeCaptureResult::NoWindow
    } else {
        NativeCaptureResult::NotRunning
    }
}

/// Захват нативного Linux LiveSplit в системе (`/proc` и путь по умолчанию или `HLSR_LIVESPLIT_NATIVE_FRAME`).
pub fn capture_native(env: Option<&Environment>) -> NativeCaptureResult {
    let frame_path = native_frame_path(env);
    capture_native_at(&frame_path, Path::new("/proc"), NATIVE_FRAME_WAIT)
}

//! Труба кадров режима `-ghrender_pipe` мода Ghosting ([`crate::ghrender::Caps::pipe`]): игра
//! пишет кадры рана не файлами `f_NNNN.tga`, а подряд (NV12 или BGRX, строки сверху вниз) в трубу,
//! которую создал и читает лаунчер. Windows — именованная труба `\\.\pipe\…`, остальное — FIFO в
//! папке задания. Игра открывает трубу по имени, а перед первым кадром пишет в журнал строку `PIPE`
//! с размером и форматом кадра: читать можно после неё.

use std::fs::File;
use std::io;
use std::path::Path;

/// Буфер трубы Windows: кадр 2560×1440 — 14 МБ, и игра не ждёт читателя на каждом куске.
#[cfg(windows)]
const BUFFER_BYTES: u32 = 16 * 1024 * 1024;

/// Читающий конец трубы и её имя для игры.
pub struct FramePipe {
    path: String,
    file: File,
}

impl FramePipe {
    /// Труба задания `id` (латиница и цифры); `dir` — папка задания (там FIFO не под Windows).
    #[cfg(windows)]
    pub fn create(_dir: &Path, id: &str) -> io::Result<FramePipe> {
        use std::os::windows::io::FromRawHandle;
        use std::sync::atomic::{AtomicU32, Ordering};
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND,
        };
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        };
        // Имя не повторяется в процессе: прошлая труба того же задания может быть ещё не закрыта.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = format!(
            r"\\.\pipe\hlsr-render-{id}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
        // Только чтение, один экземпляр, первая труба с этим именем, без клиентов из сети.
        // SAFETY: имя — строка UTF-16 с нулём на конце; дескриптор проверяется ниже.
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                BUFFER_BYTES,
                0,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: дескриптор только что создан и больше никому не принадлежит.
        let file = unsafe { File::from_raw_handle(handle) };
        Ok(FramePipe { path, file })
    }

    /// Труба задания: FIFO `frames.fifo` в папке задания. Читатель открыт сразу — мод открывает
    /// FIFO на запись без ожидания, и без читателя это ошибка.
    #[cfg(unix)]
    pub fn create(dir: &Path, _id: &str) -> io::Result<FramePipe> {
        use rustix::fs::{CWD, Mode, OFlags, mkfifoat};
        use std::os::unix::fs::OpenOptionsExt;
        let fifo = dir.join("frames.fifo");
        let path = fifo
            .to_str()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
            .to_owned();
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR)?;
        // O_NONBLOCK: иначе open ждал бы, пока игра откроет свой конец.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NONBLOCK.bits() as i32)
            .open(&fifo)?;
        Ok(FramePipe { path, file })
    }

    /// Значение `-ghrender_pipe`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Читатель кадров: чтение ждёт данные, конец — игра закрыла трубу. Звать после строки `PIPE`
    /// журнала (игра трубу уже открыла); если игра её не открывала, первое чтение — ошибка.
    pub fn into_reader(self) -> io::Result<File> {
        #[cfg(unix)]
        rustix::fs::fcntl_setfl(&self.file, rustix::fs::OFlags::empty())?;
        Ok(self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Игра открывает трубу по имени, пишет и закрывает; читатель получает всё и конец.
    #[test]
    fn game_writes_launcher_reads_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = FramePipe::create(dir.path(), "selftest").unwrap();
        let path = pipe.path().to_owned();
        let (opened, wait) = std::sync::mpsc::channel();
        let game = std::thread::spawn(move || {
            let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            opened.send(()).unwrap();
            for n in 0..3u8 {
                file.write_all(&[n; 100_000]).unwrap();
            }
        });
        // Как строка PIPE журнала: игра трубу открыла.
        wait.recv().unwrap();
        let mut data = Vec::new();
        pipe.into_reader().unwrap().read_to_end(&mut data).unwrap();
        game.join().unwrap();
        assert_eq!(data.len(), 300_000);
        assert!(data[..100_000].iter().all(|b| *b == 0) && data[200_000..].iter().all(|b| *b == 2));
    }
}

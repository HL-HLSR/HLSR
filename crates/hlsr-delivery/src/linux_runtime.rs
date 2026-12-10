//! Нативная Linux-среда запуска Ghosting Mod: Renewed (`<install>-linux`).
//!
//! Скачивает подписанный (`game-channel-stable.pem`) архив `ghosting-renewed/linux/stable.json`
//! с движком и `.so`-библиотеками мода и раскладывает его рядом с основной установкой
//! (либо поверх существующей `<install>-linux`), не трогая сохранения, демки, конфиги и
//! остальные пользовательские данные, и пробрасывает общие VPK/карты/ресурсы симлинками.

use crate::atomic::write_json_atomic;
use crate::channel_config::GHOSTING_STABLE_PUBLIC_KEY;
use crate::delivery_endpoints::is_allowed_download_url;
use crate::environment::Environment;
use crate::errors::{Code, DeliveryError, Failure, RawError};
use crate::http_client::is_loopback;
use crate::manifest_signing::{self, CheckOptions};
use crate::paths::remove_within_zone;
use crate::semver;
use hlsr_core::js;
use hlsr_core::json_store::read_json_safe;
use serde_json::{Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};
use url::Url;

pub const GAME_ID: &str = "ghosting-renewed";
pub const PLATFORM: &str = "linux";
pub const CHANNEL: &str = "stable";
pub const CHANNEL_URL: &str = "https://hlsr.pro/downloads/ghosting-renewed/linux/stable.json";
pub const CHANNEL_URL_ENV: &str = "HLSR_GAME_LINUX_CHANNEL_URL";
pub const CHANNEL_KEY_ENV: &str = "HLSR_GAME_LINUX_CHANNEL_KEY";
pub const MARKER: &str = ".hlsr-linux-runtime.json";
pub const MAX_ENTRIES: f64 = 10_000.0;
pub const MAX_UNCOMPRESSED_SIZE: f64 = 1_500_000_000.0;

const REQUIRED_FILES: [&str; 10] = [
    "hl2_linux",
    "bin/engine.so",
    "ghostingmod/bin/client.so",
    "ghostingmod/bin/server.so",
    "ghostingmod/bin/ghosting_verify.so",
    "ghostingmod/bin/sourceoptimizetool.so",
    "bin/episodic/client.so",
    "bin/episodic/server.so",
    "bin/episodic/ghosting_verify.so",
    "bin/episodic/sourceoptimizetool.so",
];

const USER_DIR_NAMES: [&str; 9] = [
    "save",
    "SAVE",
    "demos",
    "runs",
    "cfg",
    "custom",
    "screenshots",
    "download",
    "downloadlists",
];

const USER_FILE_NAMES: [&str; 7] = [
    "videoconfig_linux.cfg",
    "config.cfg",
    "autoexec.cfg",
    "console.log",
    "gamestate.txt",
    "voice_ban.dt",
    "demoheader.tmp",
];

const MANAGED_MOD_CFG_FILES: [&str; 5] = [
    "valve.rc",
    "sourceoptimizetool_autoload.cfg",
    "sourceoptimizetool_fast.cfg",
    "sourceghostingtool_autoload.cfg",
    "sourceghostingtool_fast.cfg",
];

/// Известные SHA-256 официальных `ghostingmod/save/start.sav`, поставлявшихся с Ghosting Mod:
/// - `21eed747…`: базовый архив 1.0.6 (старые индексы браш-моделей `*70/*71/*72` на `d1_trainstation_01.bsp`);
/// - `9a7413ab…`: 1.0.10;
/// - `75040081…`: 1.0.11–1.0.15 (под обновлённую `d1_trainstation_01.bsp` с `*71/*72/*73`).
///
/// Если у игрока в `<install>-linux/ghostingmod/save/start.sav` лежит один из этих штатных файлов,
/// а в базовой установке уже более новая версия, файл безопасно обновляется без риска затереть
/// пользовательское сохранение.
const KNOWN_BUNDLED_START_SAV_SHA256: [&str; 3] = [
    "21eed74718e41f17f57b691c249f96289c630c1b3bdf24bdc398855780e7e9ab",
    "9a7413ab94956be3f658ea5e2dcfd9bcceabf107162a1ad86dd688398fdd791c",
    "75040081c62b398605ad098aebf385d07fdb89a96a748e2ff1018f155e124205",
];

#[derive(Debug, Clone)]
pub struct LinuxRuntimeManifest {
    pub version: String,
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub providers: Vec<Value>,
}

/// Каталог Linux-среды: сама `install_path`, если там уже лежит standalone `hl2_linux`
/// без `hl2.exe`, иначе соседний `<имя>-linux` (как в [`crate::manifests::native_linux_root`]).
pub fn target_dir(install_path: &Path) -> PathBuf {
    if install_path.join("hl2_linux").is_file() && !install_path.join("hl2.exe").exists() {
        return install_path.to_path_buf();
    }
    let name = install_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| GAME_ID.to_owned());
    match install_path.parent() {
        Some(parent) => parent.join(format!("{name}-linux")),
        None => PathBuf::from(format!("{name}-linux")),
    }
}

/// Установленная версия Linux-среды из `.hlsr-linux-runtime.json`.
pub fn installed_version(linux_root: &Path) -> Option<String> {
    let data = read_json_safe(&linux_root.join(MARKER));
    let version = data.get("version")?.as_str()?;
    semver::parse(version)?;
    Some(version.to_owned())
}

/// Присутствуют ли ключевые бинарники нативной Linux-сборки.
pub fn is_runtime_complete(linux_root: &Path) -> bool {
    REQUIRED_FILES
        .iter()
        .all(|rel| linux_root.join(rel).is_file())
}

/// Итоговые `(channel_url, trusted_public_keys)` с учётом режима сборки и отладочных env.
pub fn resolve_channel_source(
    env: &Environment,
    has_channel_service: bool,
) -> Option<(String, Vec<String>)> {
    if cfg!(any(debug_assertions, feature = "dev-hooks")) && !env.is_production() {
        if let Some(raw) = env.var(CHANNEL_URL_ENV) {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
                return None;
            }
            let key = env
                .var(CHANNEL_KEY_ENV)
                .map(|raw| raw.replace("\\n", "\n"))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| GHOSTING_STABLE_PUBLIC_KEY.to_owned());
            return Some((trimmed.to_owned(), vec![key]));
        }
        // Юнит-тесты с моком основного канала (`HLSR_GAME_DELIVERY_CHANNEL_URL`) или без
        // `ChannelService` не должны ходить во внешнюю сеть.
        if !has_channel_service || env.var("HLSR_GAME_DELIVERY_CHANNEL_URL").is_some() {
            return None;
        }
    } else if !has_channel_service {
        return None;
    }

    Some((
        CHANNEL_URL.to_owned(),
        vec![GHOSTING_STABLE_PUBLIC_KEY.to_owned()],
    ))
}

fn allowed_runtime_url(url: &str, is_production: bool) -> bool {
    if is_allowed_download_url(url) {
        return true;
    }
    if cfg!(any(debug_assertions, feature = "dev-hooks")) && !is_production {
        return Url::parse(url)
            .is_ok_and(|u| u.scheme() == "http" && is_loopback(u.host_str().unwrap_or("")));
    }
    false
}

/// Проверка подписанного манифеста `ghosting-renewed/linux/stable.json`.
pub fn validate_manifest(
    data: &Value,
    is_production: bool,
    public_keys: &[String],
) -> Result<LinuxRuntimeManifest, Failure> {
    let invalid = |msg: String| DeliveryError::new(Code::ManifestInvalid, msg);
    let Some(obj) = data.as_object() else {
        return Err(invalid("Манифест Linux-среды должен быть JSON-объектом".to_owned()).into());
    };
    if obj.get("schemaVersion").and_then(Value::as_i64) != Some(1) {
        return Err(invalid("Неподдерживаемая schemaVersion Linux-среды".to_owned()).into());
    }
    if obj.get("gameId").and_then(Value::as_str) != Some(GAME_ID) {
        return Err(invalid("Чужой gameId в манифесте Linux-среды".to_owned()).into());
    }
    if obj.get("platform").and_then(Value::as_str) != Some(PLATFORM) {
        return Err(invalid("Неверная платформа в манифесте Linux-среды".to_owned()).into());
    }
    if obj.get("channel").and_then(Value::as_str) != Some(CHANNEL) {
        return Err(invalid("Неверный канал в манифесте Linux-среды".to_owned()).into());
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| semver::parse(v).is_some())
        .ok_or_else(|| invalid("Некорректная версия в манифесте Linux-среды".to_owned()))?
        .to_owned();

    let sig = manifest_signing::check(
        data,
        &CheckOptions {
            public_keys,
            required: true,
        },
    )?;
    if !sig.valid {
        return Err(invalid("Недействительная подпись манифеста Linux-среды".to_owned()).into());
    }

    let archive = obj
        .get("archive")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("В манифесте Linux-среды отсутствует archive".to_owned()))?;
    let filename = archive
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\'))
        .ok_or_else(|| invalid("Некорректное имя архива Linux-среды".to_owned()))?
        .to_owned();
    let size = archive
        .get("size")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0)
        .ok_or_else(|| invalid("Некорректный размер архива Linux-среды".to_owned()))?;
    let sha256 = archive
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| invalid("Некорректный SHA-256 архива Linux-среды".to_owned()))?
        .to_owned();
    let providers = archive
        .get("providers")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| invalid("В манифесте Linux-среды нет источников".to_owned()))?;

    let mut validated_providers = Vec::with_capacity(providers.len());
    for provider in providers {
        let Some(pobj) = provider.as_object() else {
            return Err(invalid("Некорректный провайдер Linux-среды".to_owned()).into());
        };
        let url = pobj
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| invalid("У провайдера Linux-среды отсутствует url".to_owned()))?;
        if !allowed_runtime_url(url, is_production) {
            return Err(invalid(format!("Недопустимый URL источника Linux-среды: {url}")).into());
        }
        validated_providers.push(provider.clone());
    }

    Ok(LinuxRuntimeManifest {
        version,
        filename,
        size,
        sha256,
        providers: validated_providers,
    })
}

fn is_protected_rel(rel: &Path, is_dir: bool) -> bool {
    let mut parts = rel.components().filter_map(|c| match c {
        Component::Normal(s) => s.to_str(),
        _ => None,
    });
    let Some(first) = parts.next() else {
        return false;
    };
    if first.starts_with(".hlsr-") || USER_FILE_NAMES.contains(&first) {
        return true;
    }
    if let Some(second) = parts.next() {
        if second.eq_ignore_ascii_case("cfg") {
            return match (parts.next(), parts.next()) {
                (None, _) => !is_dir,
                (Some(name), None) if !is_dir => !MANAGED_MOD_CFG_FILES
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name)),
                _ => true,
            };
        }
        if USER_DIR_NAMES.contains(&second) || USER_FILE_NAMES.contains(&second) {
            return true;
        }
    }
    false
}

fn ensure_executable_if_needed(path: &Path) -> Result<(), Failure> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let is_exec = matches!(name, "hl2_linux" | "hl2.sh" | "vpk_linux32")
            || name.ends_with(".so")
            || name.contains(".so.");
        if is_exec {
            let mut perms = fs::metadata(path)
                .map_err(|e| RawError::fs(&e, "stat", path))?
                .permissions();
            let mode = perms.mode();
            if mode & 0o111 != 0o111 {
                perms.set_mode(mode | 0o755);
                fs::set_permissions(path, perms).map_err(|e| RawError::fs(&e, "chmod", path))?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn remove_conflicting_case_symlinks(dst_dir: &Path, name: &std::ffi::OsStr) {
    #[cfg(unix)]
    {
        let target_lower = name.to_string_lossy().to_ascii_lowercase();
        let Ok(entries) = fs::read_dir(dst_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let existing_name = entry.file_name();
            if existing_name != name
                && existing_name.to_string_lossy().to_ascii_lowercase() == target_lower
                && let Ok(meta) = fs::symlink_metadata(entry.path())
                && meta.file_type().is_symlink()
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (dst_dir, name);
}

fn copy_runtime_tree(src_root: &Path, dst_root: &Path, rel: &Path) -> Result<(), Failure> {
    let src_dir = if rel.as_os_str().is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let dst_dir = if rel.as_os_str().is_empty() {
        dst_root.to_path_buf()
    } else {
        dst_root.join(rel)
    };
    // Если раньше каталог (например, `ghostingmod/resource`) был симлинком на Windows-установку,
    // отвязываем его до `create_dir_all`, чтобы не писать Linux-файлы в `install_path`.
    if !rel.as_os_str().is_empty()
        && let Ok(meta) = fs::symlink_metadata(&dst_dir)
        && meta.file_type().is_symlink()
    {
        fs::remove_file(&dst_dir).map_err(|e| RawError::fs(&e, "unlink", &dst_dir))?;
    }
    fs::create_dir_all(&dst_dir).map_err(|e| RawError::fs(&e, "mkdir", &dst_dir))?;

    let entries = fs::read_dir(&src_dir).map_err(|e| RawError::fs(&e, "readdir", &src_dir))?;
    for entry in entries {
        let entry = entry.map_err(|e| RawError::fs(&e, "readdir", &src_dir))?;
        let name = entry.file_name();
        let next_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        let src_path = entry.path();
        let meta =
            fs::symlink_metadata(&src_path).map_err(|e| RawError::fs(&e, "lstat", &src_path))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if is_protected_rel(&next_rel, meta.is_dir()) {
            continue;
        }
        let dst_path = dst_root.join(&next_rel);
        if meta.is_dir() {
            copy_runtime_tree(src_root, dst_root, &next_rel)?;
            continue;
        }
        if meta.is_file() {
            remove_conflicting_case_symlinks(&dst_dir, &name);
            if let Ok(dst_meta) = fs::symlink_metadata(&dst_path)
                && (dst_meta.file_type().is_symlink() || dst_meta.is_file())
            {
                let _ = fs::remove_file(&dst_path);
            }
            fs::copy(&src_path, &dst_path)
                .map_err(|e| RawError::fs_with_dest(&e, "copyfile", &src_path, Some(&dst_path)))?;
            ensure_executable_if_needed(&dst_path)?;
        }
    }
    Ok(())
}

/// Устанавливает распакованную Linux-сборку из `staged` в `linux_root`, сохраняя данные игрока.
pub fn apply_extracted_runtime(
    install_path: &Path,
    linux_root: &Path,
    staged: &Path,
    version: &str,
    archive_sha256: &str,
    installed_at: &str,
) -> Result<(), Failure> {
    if !is_runtime_complete(staged) {
        return Err(DeliveryError::new(
            Code::InstallFailed,
            "Архив Linux-среды не содержит обязательные файлы hl2_linux / Ghosting",
        )
        .into());
    }
    copy_runtime_tree(staged, linux_root, Path::new(""))?;
    link_shared_assets(install_path, linux_root)?;
    let marker = json!({
        "schemaVersion": 1,
        "gameId": GAME_ID,
        "platform": PLATFORM,
        "version": version,
        "archiveSha256": archive_sha256,
        "installedAt": installed_at,
    });
    write_json_atomic(&linux_root.join(MARKER), &marker)?;
    Ok(())
}

#[cfg(unix)]
fn ensure_symlink(target: &Path, link_path: &Path) -> Result<(), Failure> {
    if let Ok(meta) = fs::symlink_metadata(link_path) {
        if meta.file_type().is_symlink() {
            if fs::read_link(link_path).ok().as_deref() == Some(target) {
                return Ok(());
            }
            let _ = fs::remove_file(link_path);
        } else {
            return Ok(());
        }
    }
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent).map_err(|e| RawError::fs(&e, "mkdir", parent))?;
    }
    std::os::unix::fs::symlink(target, link_path)
        .map_err(|e| RawError::fs_with_dest(&e, "symlink", target, Some(link_path)).into())
}

#[cfg(unix)]
fn should_skip_shared_entry(name: &str) -> bool {
    if name.starts_with(".hlsr-") || name.starts_with("crash_") {
        return true;
    }
    if USER_DIR_NAMES.iter().any(|d| d.eq_ignore_ascii_case(name))
        || USER_FILE_NAMES.iter().any(|f| f.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if name.eq_ignore_ascii_case("bin")
        || name.eq_ignore_ascii_case("modelsounds.cache")
        || name.eq_ignore_ascii_case("sourcebench.csv")
    {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".exe") || lower.ends_with(".dll")
}

#[cfg(unix)]
fn link_shared_dir(src_dir: &Path, dst_dir: &Path, top_level: bool) -> Result<(), Failure> {
    use std::collections::HashMap;
    use std::ffi::OsString;

    fs::create_dir_all(dst_dir).map_err(|e| RawError::fs(&e, "mkdir", dst_dir))?;
    let mut existing_by_lower: HashMap<String, (OsString, bool, bool)> = HashMap::new();
    for existing in fs::read_dir(dst_dir)
        .map_err(|e| RawError::fs(&e, "readdir", dst_dir))?
        .flatten()
    {
        let name = existing.file_name();
        let lower = name.to_string_lossy().to_ascii_lowercase();
        if let Ok(meta) = fs::symlink_metadata(existing.path()) {
            existing_by_lower.insert(lower, (name, meta.file_type().is_symlink(), meta.is_dir()));
        }
    }

    let entries = fs::read_dir(src_dir).map_err(|e| RawError::fs(&e, "readdir", src_dir))?;
    for entry in entries {
        let entry = entry.map_err(|e| RawError::fs(&e, "readdir", src_dir))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if top_level && should_skip_shared_entry(&name_str) {
            continue;
        }
        let target = entry.path();
        let link_name = if top_level && name_str == "GameInfo.txt" {
            "gameinfo.txt".to_owned()
        } else {
            name_str.into_owned()
        };
        let lower = link_name.to_ascii_lowercase();
        let dst_path = dst_dir.join(&link_name);
        if let Some((existing_name, is_symlink, is_dir)) = existing_by_lower.get(&lower) {
            let existing_path = dst_dir.join(existing_name);
            if *existing_name == *link_name {
                if !*is_symlink && *is_dir && target.is_dir() {
                    link_shared_dir(&target, &existing_path, false)?;
                } else if *is_symlink {
                    ensure_symlink(&target, &dst_path)?;
                }
            } else if !*is_symlink && *is_dir && target.is_dir() {
                link_shared_dir(&target, &existing_path, false)?;
            }
            continue;
        }
        ensure_symlink(&target, &dst_path)?;
    }
    Ok(())
}

/// Пробрасывает симлинки на общие VPK/карты/ресурсы из `install_path` в `linux_root`.
pub fn link_shared_assets(install_path: &Path, linux_root: &Path) -> Result<(), Failure> {
    #[cfg(unix)]
    {
        if install_path == linux_root || !install_path.exists() {
            return Ok(());
        }
        for top in ["mapbase_shared", "platform"] {
            let src = install_path.join(top);
            if src.exists() {
                ensure_symlink(&src, &linux_root.join(top))?;
            }
        }
        for sub in ["hl2", "ghostingmod"] {
            let src_dir = install_path.join(sub);
            if !src_dir.is_dir() {
                continue;
            }
            link_shared_dir(&src_dir, &linux_root.join(sub), true)?;
        }
        // Копируем отсутствующие штатные сейвы из базовой (Windows) установки,
        // не перезаписывая существующие сейвы игрока.
        sync_missing_saves(install_path, linux_root)?;
        // На всякий случай поддерживаем симлинк для --opengl.
        let opengl_lib = linux_root.join("bin").join("opengl").join("libtogl.so");
        if !opengl_lib.exists() && linux_root.join("bin").join("libtogl_opengl.so").is_file() {
            ensure_symlink(Path::new("../libtogl_opengl.so"), &opengl_lib)?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (install_path, linux_root);
    }
    Ok(())
}

/// Копирует отсутствующие сейвы (`.sav`, `.tga`, `.hl1/.hl2/.hl3` и т.д.) из
/// `install_path/<mod>/save` в `linux_root/<mod>/save` для `ghostingmod`, `episodic` и `ep2`.
/// Существующие файлы игрока (без учёта регистра) не перезаписываются; исключение — штатный
/// `ghostingmod/save/start.sav`, если его SHA-256 совпадает с известной официальной версией
/// из прошлых сборок мода, а в `install_path` уже лежит обновлённый `start.sav`. Сами файлы
/// копируются, а не симлинкаются, чтобы сохранения на Linux оставались независимыми.
pub fn sync_missing_saves(install_path: &Path, linux_root: &Path) -> Result<(), Failure> {
    sync_missing_saves_inner(install_path, linux_root, &KNOWN_BUNDLED_START_SAV_SHA256)
}

fn sync_missing_saves_inner(
    install_path: &Path,
    linux_root: &Path,
    known_bundled_start_hashes: &[&str],
) -> Result<(), Failure> {
    use std::collections::HashMap;

    if install_path == linux_root || !install_path.exists() {
        return Ok(());
    }
    for mod_dir in ["ghostingmod", "episodic", "ep2"] {
        let src_mod = install_path.join(mod_dir);
        let dst_mod = linux_root.join(mod_dir);
        if !src_mod.is_dir() || !dst_mod.is_dir() {
            continue;
        }
        let src_save = find_save_dir(&src_mod);
        let Some(src_save) = src_save else {
            continue;
        };
        let dst_save = dst_mod.join("save");
        if let Ok(meta) = fs::symlink_metadata(&dst_save)
            && meta.file_type().is_symlink()
        {
            continue;
        }
        fs::create_dir_all(&dst_save).map_err(|e| RawError::fs(&e, "mkdir", &dst_save))?;
        let mut existing_by_lower: HashMap<String, PathBuf> = fs::read_dir(&dst_save)
            .map_err(|e| RawError::fs(&e, "readdir", &dst_save))?
            .flatten()
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().to_ascii_lowercase(),
                    entry.path(),
                )
            })
            .collect();
        for entry in fs::read_dir(&src_save)
            .map_err(|e| RawError::fs(&e, "readdir", &src_save))?
            .flatten()
        {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let name = entry.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            let src_file = entry.path();
            if let Some(existing_path) = existing_by_lower.get(&lower) {
                if mod_dir == "ghostingmod"
                    && lower == "start.sav"
                    && existing_path.is_file()
                    && let (Ok(dst_hash), Ok(src_hash)) =
                        (file_sha256_hex(existing_path), file_sha256_hex(&src_file))
                    && dst_hash != src_hash
                    && known_bundled_start_hashes
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(&dst_hash))
                {
                    fs::copy(&src_file, existing_path).map_err(|e| {
                        RawError::fs_with_dest(&e, "copyfile", &src_file, Some(existing_path))
                    })?;
                }
                continue;
            }
            let dst_file = dst_save.join(&name);
            fs::copy(&src_file, &dst_file)
                .map_err(|e| RawError::fs_with_dest(&e, "copyfile", &src_file, Some(&dst_file)))?;
            existing_by_lower.insert(lower, dst_file);
        }
    }
    Ok(())
}

fn file_sha256_hex(path: &Path) -> Result<String, std::io::Error> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn find_save_dir(mod_dir: &Path) -> Option<PathBuf> {
    let direct = mod_dir.join("save");
    if direct.is_dir() {
        return Some(direct);
    }
    let entries = fs::read_dir(mod_dir).ok()?;
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case("save")
            && entry.path().is_dir()
        {
            return Some(entry.path());
        }
    }
    None
}

/// Очистка временной распаковки и скачанного архива в конце синхронизации Linux-среды.
pub fn cleanup_staging(zone: &Path, staging: &Path, archive_path: Option<&Path>) {
    let _ = remove_within_zone(zone, staging);
    if let Some(archive) = archive_path
        && js::truthy(&json!(archive.to_string_lossy()))
    {
        let _ = fs::remove_file(archive);
    }
}

#[cfg(unix)]
const COMPAT32_FALLBACK_SOURCE_SUBDIR: &str = "compat32-fallback";
#[cfg(unix)]
const COMPAT32_FALLBACK_LINK_SUBDIR: &str = ".compat32-fallback";

/// Конкретные 32-битные библиотеки, которые безопасно брать из Steam Linux Runtime, если их нет
/// ни в системе, ни в `bin/compat32-fallback/` (иначе из scout-рантайма не тянутся лишние старые `.so`).
#[cfg(unix)]
const STEAM_RUNTIME_FALLBACK_LIBS: &[&str] = &[
    "libfontconfig.so.1",
    "libfreetype.so.6",
    "libexpat.so.1",
    "libz.so.1",
];

/// Системные и графические 32-битные библиотеки, которые нельзя подменять из fallback-набора:
/// их всегда должна отдавать сама система, чтобы не сломать glibc, Vulkan/Mesa, DRM и X11/Wayland.
#[cfg(unix)]
const HOST_ONLY_LIB_PREFIXES: &[&str] = &[
    "ld-linux",
    "libc.so",
    "libm.so",
    "libdl.so",
    "librt.so",
    "libpthread.so",
    "libresolv.so",
    "libnsl.so",
    "libutil.so",
    "libanl.so",
    "libcrypt.so",
    "libstdc++.so",
    "libgcc_s.so",
    "libvulkan",
    "libGL",
    "libEGL",
    "libGLES",
    "libdrm",
    "libgbm",
    "libwayland",
    "libxcb",
    "libX11",
    "libXext",
    "libXrender",
    "libXrandr",
    "libXi",
    "libXfixes",
    "libXcursor",
    "libXinerama",
    "libXxf86vm",
    "libxshmfence",
    "libLLVM",
    "libelf.so",
    "libzstd.so",
    "libasound",
    "libpulse",
    "libpipewire",
    "libdbus",
    "libsystemd",
    "libudev",
    "libnss_",
];

#[cfg(unix)]
fn is_shared_lib_name(name: &str) -> bool {
    name.ends_with(".so") || name.contains(".so.")
}

#[cfg(unix)]
fn is_host_only_lib(name: &str) -> bool {
    HOST_ONLY_LIB_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(unix)]
fn is_elf32(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 5];
    std::io::Read::read_exact(&mut file, &mut header).is_ok()
        && header == [0x7f, b'E', b'L', b'F', 1]
}

#[cfg(unix)]
fn collect_elf32_names(dir: &Path, out: &mut std::collections::HashSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_shared_lib_name(name_str) && is_elf32(&entry.path()) {
            out.insert(name_str.to_owned());
        }
    }
}

#[cfg(unix)]
fn default_host_lib32_dirs() -> Vec<PathBuf> {
    [
        "/usr/lib32",
        "/lib32",
        "/usr/lib/i386-linux-gnu",
        "/lib/i386-linux-gnu",
        "/usr/lib",
        "/lib",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

#[cfg(unix)]
fn default_steam_runtime_lib32_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        let steam_roots = [
            home.join(".local/share/Steam"),
            home.join(".steam/root"),
            home.join(".steam/steam"),
            home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        ];
        for root in steam_roots {
            dirs.push(
                root.join(
                    "steamapps/common/SteamLinuxRuntime/steam-runtime/usr/lib/i386-linux-gnu",
                ),
            );
            dirs.push(
                root.join("steamapps/common/SteamLinuxRuntime/steam-runtime/lib/i386-linux-gnu"),
            );
            dirs.push(
                root.join(
                    "steamapps/common/LegacySteamRuntime/steam-runtime/usr/lib/i386-linux-gnu",
                ),
            );
            dirs.push(
                root.join("steamapps/common/LegacySteamRuntime/steam-runtime/lib/i386-linux-gnu"),
            );
            dirs.push(root.join("ubuntu12_32/steam-runtime/pinned_libs_32"));
            dirs.push(root.join("ubuntu12_32/steam-runtime/i386/usr/lib/i386-linux-gnu"));
            dirs.push(root.join("ubuntu12_32/steam-runtime/i386/lib/i386-linux-gnu"));
        }
    }
    dirs
}

#[cfg(unix)]
fn prepare_compat32_fallback_inner(
    linux_root: &Path,
    host_lib_dirs: &[PathBuf],
    source_dirs: &[PathBuf],
    steam_runtime_dirs: &[PathBuf],
) -> Option<PathBuf> {
    use std::collections::HashSet;

    let bin_dir = linux_root.join("bin");
    let link_dir = bin_dir.join(COMPAT32_FALLBACK_LINK_SUBDIR);

    let mut known_libs = HashSet::new();
    collect_elf32_names(&bin_dir, &mut known_libs);
    collect_elf32_names(&bin_dir.join("compat32"), &mut known_libs);
    for dir in host_lib_dirs {
        collect_elf32_names(dir, &mut known_libs);
    }

    let mut planned: Vec<(String, PathBuf)> = Vec::new();
    for dir in source_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                Some((name, entry.path()))
            })
            .collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, path) in names {
            if !is_shared_lib_name(&name)
                || is_host_only_lib(&name)
                || known_libs.contains(&name)
                || !is_elf32(&path)
            {
                continue;
            }
            let target = fs::canonicalize(&path).unwrap_or(path);
            known_libs.insert(name.clone());
            planned.push((name, target));
        }
    }

    for &lib_name in STEAM_RUNTIME_FALLBACK_LIBS {
        if known_libs.contains(lib_name) {
            continue;
        }
        for dir in steam_runtime_dirs {
            let candidate = dir.join(lib_name);
            if is_elf32(&candidate) {
                let target = fs::canonicalize(&candidate).unwrap_or(candidate);
                known_libs.insert(lib_name.to_owned());
                planned.push((lib_name.to_owned(), target));
                break;
            }
        }
    }

    if planned.is_empty() {
        if link_dir.exists() {
            let _ = fs::remove_dir_all(&link_dir);
        }
        return None;
    }

    if fs::create_dir_all(&link_dir).is_err() {
        return None;
    }

    let wanted: HashSet<&str> = planned.iter().map(|(name, _)| name.as_str()).collect();
    if let Ok(existing) = fs::read_dir(&link_dir) {
        for entry in existing.flatten() {
            let keep = entry
                .file_name()
                .to_str()
                .is_some_and(|name| wanted.contains(name));
            if !keep {
                let path = entry.path();
                if path.is_dir() && !path.is_symlink() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    let mut linked = 0usize;
    for (name, target) in &planned {
        if ensure_symlink(target, &link_dir.join(name)).is_ok() {
            linked += 1;
        }
    }
    if linked == 0 {
        let _ = fs::remove_dir_all(&link_dir);
        return None;
    }
    Some(link_dir)
}

/// Собирает `<linux_root>/bin/.compat32-fallback/` с симлинками только на те 32-битные
/// `.so`, которых нет в системных каталогах `host_lib_dirs`, `bin/` и `bin/compat32/`.
///
/// Не перекрывает системные библиотеки и никогда не подменяет базовые libc/libstdc++/Vulkan/Mesa/X11.
#[cfg(unix)]
pub fn prepare_compat32_fallback_with_sources(
    linux_root: &Path,
    host_lib_dirs: &[PathBuf],
    source_dirs: &[PathBuf],
) -> Option<PathBuf> {
    prepare_compat32_fallback_inner(linux_root, host_lib_dirs, source_dirs, &[])
}

/// Готовит каталог с недостающими 32-битными библиотеками для запуска `hl2_linux`
/// (из `bin/compat32-fallback/` и Steam Linux Runtime, без перекрытия системных библиотек).
pub fn prepare_compat32_fallback(linux_root: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let host_dirs = default_host_lib32_dirs();
        let bundled_dirs = [linux_root.join("bin").join(COMPAT32_FALLBACK_SOURCE_SUBDIR)];
        let steam_dirs = default_steam_runtime_lib32_dirs();
        prepare_compat32_fallback_inner(linux_root, &host_dirs, &bundled_dirs, &steam_dirs)
    }
    #[cfg(not(unix))]
    {
        let _ = linux_root;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_missing_saves_updates_known_bundled_start_sav_but_keeps_custom() {
        let tmp = tempfile::tempdir().unwrap();
        let win_root = tmp.path().join("ghosting-renewed");
        let linux_root = tmp.path().join("ghosting-renewed-linux");
        fs::create_dir_all(win_root.join("ghostingmod/save")).unwrap();
        fs::create_dir_all(linux_root.join("ghostingmod/save")).unwrap();

        let old_bundled = b"OLD-1.0.6-START-SAV";
        let new_bundled = b"NEW-1.0.15-START-SAV";
        let custom_player = b"PLAYER-CUSTOM-START-SAV";

        fs::write(win_root.join("ghostingmod/save/start.sav"), new_bundled).unwrap();
        fs::write(linux_root.join("ghostingmod/save/start.sav"), old_bundled).unwrap();
        let old_hash = file_sha256_hex(&linux_root.join("ghostingmod/save/start.sav")).unwrap();

        // Устаревший штатный start.sav обновляется из базовой установки.
        sync_missing_saves_inner(&win_root, &linux_root, &[old_hash.as_str()]).unwrap();
        assert_eq!(
            fs::read(linux_root.join("ghostingmod/save/start.sav")).unwrap(),
            new_bundled
        );

        // Пользовательский start.sav с неизвестным хешем не трогается.
        fs::write(linux_root.join("ghostingmod/save/start.sav"), custom_player).unwrap();
        sync_missing_saves_inner(&win_root, &linux_root, &[old_hash.as_str()]).unwrap();
        assert_eq!(
            fs::read(linux_root.join("ghostingmod/save/start.sav")).unwrap(),
            custom_player
        );
    }
}

//! Исправленные под Wine компоненты LiveSplit (`linux/LiveSplitFixes.js`).
//!
//! Файл заменяется, только если на диске ровно та сборка, из которой сделано исправление (по
//! sha256): компонент, который пользователь обновил сам, лаунчер не трогает. Исправления лежат в
//! `resources/livesplit-fixes`.

use crate::atomic::write_file_atomic;
use crate::errors::RawError;
use crate::file_ops::hex;
use crate::game_binds::Encoding;
use crate::livesplit_splits::COMPONENTS_DIRECTORY;
use crate::node_fs;
use hlsr_core::js::path::NodePath;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// `FIXES_DIRECTORY`: папка исправлений в каталоге ресурсов.
pub const FIXES_DIRECTORY: &str = "livesplit-fixes";

/// `System.Runtime.CompilerServices.Unsafe.dll` 6.0.0.0 из официальной сборки LiveSplit 1.8.37
/// (NuGet `System.Runtime.CompilerServices.Unsafe` 6.0.0, MIT). Лежит в `resources/livesplit-components`
/// и чинит `0x80131040` у пользователей со старой или частично обновлённой папкой LiveSplit.
pub const UNSAFE_DLL: &str = "System.Runtime.CompilerServices.Unsafe.dll";
pub const UNSAFE_DLL_SHA256: &str =
    "37768488e8ef45729bc7d9a2677633c6450042975bb96516e186da6cb9cd0dcf";
pub const LIVESPLIT_CONFIG: &str = "LiveSplit.exe.config";

const UNSAFE_ASSEMBLY_NAME: &str = "System.Runtime.CompilerServices.Unsafe";
const UNSAFE_TARGET_VERSION: (u32, u32, u32, u32) = (6, 0, 0, 0);

const UNSAFE_BINDING_BLOCK: &str = concat!(
    "      <dependentAssembly>\r\n",
    "        <assemblyIdentity name=\"System.Runtime.CompilerServices.Unsafe\" publicKeyToken=\"b03f5f7f11d50a3a\" culture=\"neutral\" />\r\n",
    "        <bindingRedirect oldVersion=\"0.0.0.0-6.0.0.0\" newVersion=\"6.0.0.0\" />\r\n",
    "      </dependentAssembly>",
);

const DEFAULT_LIVESPLIT_CONFIG: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n",
    "<configuration>\r\n",
    "  <startup>\r\n",
    "    <supportedRuntime version=\"v4.0\" sku=\".NETFramework,Version=v4.8.1\" />\r\n",
    "  </startup>\r\n",
    "  <runtime>\r\n",
    "    <loadFromRemoteSources enabled=\"true\" />\r\n",
    "    <assemblyBinding xmlns=\"urn:schemas-microsoft-com:asm.v1\">\r\n",
    "      <dependentAssembly>\r\n",
    "        <assemblyIdentity name=\"System.Resources.Extensions\" publicKeyToken=\"cc7b13ffcd2ddd51\" culture=\"neutral\" />\r\n",
    "        <bindingRedirect oldVersion=\"0.0.0.0-6.0.0.0\" newVersion=\"6.0.0.0\" />\r\n",
    "      </dependentAssembly>\r\n",
    "      <dependentAssembly>\r\n",
    "        <assemblyIdentity name=\"ICSharpCode.SharpZipLib\" publicKeyToken=\"1b03e6acf1164f73\" culture=\"neutral\" />\r\n",
    "        <bindingRedirect oldVersion=\"0.0.0.0-1.3.3.11\" newVersion=\"1.3.3.11\" />\r\n",
    "      </dependentAssembly>\r\n",
    "      <dependentAssembly>\r\n",
    "        <assemblyIdentity name=\"System.Memory\" publicKeyToken=\"cc7b13ffcd2ddd51\" culture=\"neutral\" />\r\n",
    "        <bindingRedirect oldVersion=\"0.0.0.0-4.0.1.2\" newVersion=\"4.0.1.2\" />\r\n",
    "      </dependentAssembly>\r\n",
    "      <dependentAssembly>\r\n",
    "        <assemblyIdentity name=\"System.Runtime.CompilerServices.Unsafe\" publicKeyToken=\"b03f5f7f11d50a3a\" culture=\"neutral\" />\r\n",
    "        <bindingRedirect oldVersion=\"0.0.0.0-6.0.0.0\" newVersion=\"6.0.0.0\" />\r\n",
    "      </dependentAssembly>\r\n",
    "    </assemblyBinding>\r\n",
    "  </runtime>\r\n",
    "</configuration>\r\n",
);

/// Запись таблицы `LIVESPLIT_FIXES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fix<'a> {
    /// Путь внутри папки LiveSplit (через `/`).
    pub target: &'a str,
    /// Имя исправленного файла в `FIXES_DIRECTORY`.
    pub source: &'a str,
    /// sha256 исходной сборки.
    pub original: &'a str,
    /// sha256 исправленной сборки.
    pub fixed: &'a str,
}

/// `LIVESPLIT_FIXES`. SourceSplit 3.3.4.6: если LiveSplit запущен раньше игры, wine-mono
/// бросает `ArgumentOutOfRangeException` из `Process.MainModule`, пока у только что созданного
/// процесса пуст список модулей, и SourceSplit показывает окно ошибки (в Windows там
/// `Win32Exception`, её он пропускает). В исправлении этот вызов в `TryGetGameProcess` возвращает
/// `null`, и SourceSplit повторяет попытку. Патч: `scripts/sourcesplit-patch/patch.cs`.
pub const LIVESPLIT_FIXES: [Fix<'static>; 1] = [Fix {
    target: "Components/LiveSplit.SourceSplit.dll",
    source: "LiveSplit.SourceSplit.dll",
    original: "f8461b811571dbede634c9bd048d6fc05a64d5e949a52e2ec339bc27149871e8",
    fixed: "a02c1a2b545b0b17b889a795f7fd5ddc44807398d9ad4c683292aa2a558a20f1",
}];

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn sha256_of(file: &Path) -> Result<String, RawError> {
    Ok(hex(&Sha256::digest(node_fs::read_bytes(file)?)))
}

/// `applyLiveSplitFixes(root, {resourcesPath, fixes})`: пути заменённых файлов относительно
/// папки LiveSplit. Файла нет или он другой сборки — запись пропускается; исправление в
/// ресурсах не читается — ошибка чтения; не сходится с таблицей — «повреждено». Копия идёт
/// через временный файл `<цель>.<pid>.tmp`, при сбое переименования он остаётся (как в 0.4.7).
pub fn apply_live_split_fixes(
    root: &Path,
    resources_path: &Path,
    fixes: &[Fix<'_>],
) -> Result<Vec<String>, RawError> {
    let native = NodePath::native();
    let mut applied = Vec::new();
    for fix in fixes {
        let target = PathBuf::from(native.join(&[&text(root), fix.target]));
        let Ok(current) = sha256_of(&target) else {
            continue;
        };
        if current != fix.original {
            continue;
        }
        let source =
            PathBuf::from(native.join(&[&text(resources_path), FIXES_DIRECTORY, fix.source]));
        if sha256_of(&source)? != fix.fixed {
            return Err(RawError::new(format!(
                "Исправление LiveSplit повреждено: {}",
                fix.source
            )));
        }
        let temporary = PathBuf::from(format!("{}.{}.tmp", text(&target), std::process::id()));
        node_fs::copy_file(&source, &temporary)?;
        std::fs::rename(&temporary, &target)
            .map_err(|error| RawError::fs_with_dest(&error, "rename", &temporary, Some(&target)))?;
        applied.push(fix.target.to_owned());
    }
    Ok(applied)
}

fn parse_version(raw: &str) -> Option<(u32, u32, u32, u32)> {
    let mut parts = raw.trim().split('.');
    let a = parts.next()?.parse::<u32>().ok()?;
    let b = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let c = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let d = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b, c, d))
}

fn attr_value<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let needle = format!("{attr}={quote}");
        if let Some(pos) = tag.find(&needle) {
            let rest = &tag[pos + needle.len()..];
            if let Some(end) = rest.find(quote) {
                return Some(&rest[..end]);
            }
        }
    }
    None
}

fn dependent_assembly_blocks(xml: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<dependentAssembly") {
        let after = &rest[start..];
        let Some(end) = after.find("</dependentAssembly>") else {
            break;
        };
        let total = end + "</dependentAssembly>".len();
        blocks.push(&after[..total]);
        rest = &after[total..];
    }
    blocks
}

fn extract_startup_block(xml: &str) -> Option<&str> {
    let start = xml.find("<startup")?;
    let after = &xml[start..];
    let end = after.find("</startup>")?;
    Some(&after[..end + "</startup>".len()])
}

fn indent_block(block: &str, indent: &str) -> String {
    let lines: Vec<&str> = block
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut out = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let last = idx + 1 == lines.len();
        let pad = if idx == 0 || last {
            indent.to_owned()
        } else {
            format!("{indent}  ")
        };
        out.push(format!("{pad}{line}"));
    }
    out.join("\r\n")
}

/// Нормализует `LiveSplit.exe.config`: объединяет несколько `<assemblyBinding>` в один,
/// сохраняя существующие перенаправления (для совместимости со старыми сборками LiveSplit),
/// и гарантирует перенаправление `System.Runtime.CompilerServices.Unsafe` на `6.0.0.0`
/// (или сохраняет более новую версию, если пользователь сам обновил LiveSplit).
/// Возвращает `(текст_конфига, есть_более_новая_версия_unsafe)`.
fn normalize_livesplit_config(existing: Option<&str>) -> (String, bool) {
    let Some(xml) = existing.filter(|text| text.contains("<configuration")) else {
        return (DEFAULT_LIVESPLIT_CONFIG.to_owned(), false);
    };
    let blocks = dependent_assembly_blocks(xml);
    let mut unsafe_ver: Option<(u32, u32, u32, u32)> = None;
    for block in &blocks {
        if attr_value(block, "name") == Some(UNSAFE_ASSEMBLY_NAME)
            && let Some(ver) = attr_value(block, "newVersion").and_then(parse_version)
        {
            unsafe_ver = Some(match unsafe_ver {
                Some(prev) if prev >= ver => prev,
                _ => ver,
            });
        }
    }
    let newer_unsafe = unsafe_ver.is_some_and(|v| v > UNSAFE_TARGET_VERSION);
    let binding_count = xml.matches("<assemblyBinding").count();
    let has_remote_sources = xml.contains("<loadFromRemoteSources");
    let unsafe_ok = unsafe_ver.is_some_and(|v| v >= UNSAFE_TARGET_VERSION);
    if binding_count == 1 && has_remote_sources && unsafe_ok {
        return (xml.to_owned(), newer_unsafe);
    }

    let mut preserved: Vec<(String, String)> = Vec::new();
    let mut kept_unsafe = false;
    for block in blocks {
        let Some(name) = attr_value(block, "name") else {
            continue;
        };
        if name == UNSAFE_ASSEMBLY_NAME {
            if newer_unsafe {
                let ver = attr_value(block, "newVersion").and_then(parse_version);
                if ver == unsafe_ver && !kept_unsafe {
                    preserved.push((name.to_owned(), indent_block(block, "      ")));
                    kept_unsafe = true;
                }
            }
            continue;
        }
        let formatted = indent_block(block, "      ");
        if let Some(slot) = preserved.iter_mut().find(|(n, _)| n == name) {
            slot.1 = formatted;
        } else {
            preserved.push((name.to_owned(), formatted));
        }
    }
    if !kept_unsafe {
        preserved.push((
            UNSAFE_ASSEMBLY_NAME.to_owned(),
            UNSAFE_BINDING_BLOCK.to_owned(),
        ));
    }

    let startup = extract_startup_block(xml)
        .map(|block| indent_block(block, "  "))
        .unwrap_or_else(|| {
            concat!(
                "  <startup>\r\n",
                "    <supportedRuntime version=\"v4.0\" sku=\".NETFramework,Version=v4.8.1\" />\r\n",
                "  </startup>",
            )
            .to_owned()
        });
    let body = preserved
        .into_iter()
        .map(|(_, block)| block)
        .collect::<Vec<_>>()
        .join("\r\n");
    let rebuilt = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
         <configuration>\r\n\
         {startup}\r\n\
         \x20 <runtime>\r\n\
         \x20   <loadFromRemoteSources enabled=\"true\" />\r\n\
         \x20   <assemblyBinding xmlns=\"urn:schemas-microsoft-com:asm.v1\">\r\n\
         {body}\r\n\
         \x20   </assemblyBinding>\r\n\
         \x20 </runtime>\r\n\
         </configuration>\r\n"
    );
    (rebuilt, newer_unsafe)
}

/// Чинит привязки .NET Framework перед запуском Windows-версии `LiveSplit.exe` (Windows и Proton):
/// 1. Удаляет лишний `Components/System.Runtime.CompilerServices.Unsafe.dll`, который перехватывает
///    загрузку корневой сборки и вызывает `0x80131040`.
/// 2. Объединяет `<assemblyBinding>` в `LiveSplit.exe.config` в один блок с перенаправлением
///    `System.Runtime.CompilerServices.Unsafe` на `6.0.0.0` (если пользователь не поставил версию
///    новее `6.0.0.0`).
/// 3. Восстанавливает корневой `System.Runtime.CompilerServices.Unsafe.dll` (`6.0.0.0`) из
///    `resources/livesplit-components`, если он отсутствует или устарел.
pub fn repair_runtime_bindings(
    root: &Path,
    resources_path: &Path,
) -> Result<Vec<String>, RawError> {
    let native = NodePath::native();
    let mut repaired = Vec::new();

    let stray = PathBuf::from(native.join(&[&text(root), "Components", UNSAFE_DLL]));
    if std::fs::symlink_metadata(&stray).is_ok() {
        std::fs::remove_file(&stray).map_err(|error| RawError::fs(&error, "unlink", &stray))?;
        repaired.push(format!("Components/{UNSAFE_DLL}"));
    }

    let config_path = PathBuf::from(native.join(&[&text(root), LIVESPLIT_CONFIG]));
    let core_dll = PathBuf::from(native.join(&[&text(root), "LiveSplit.Core.dll"]));
    let existing_cfg = node_fs::read_text(&config_path, Encoding::Utf8).ok();
    let is_real_install = existing_cfg.is_some() || core_dll.is_file();
    if !is_real_install {
        return Ok(repaired);
    }

    let (desired_cfg, newer_unsafe) = normalize_livesplit_config(existing_cfg.as_deref());
    if existing_cfg.as_deref() != Some(desired_cfg.as_str()) {
        write_file_atomic(&config_path, desired_cfg.as_bytes())?;
        repaired.push(LIVESPLIT_CONFIG.to_owned());
    }

    if !newer_unsafe {
        let target = PathBuf::from(native.join(&[&text(root), UNSAFE_DLL]));
        let matches = sha256_of(&target).is_ok_and(|digest| digest == UNSAFE_DLL_SHA256);
        if !matches {
            let source = PathBuf::from(native.join(&[
                &text(resources_path),
                COMPONENTS_DIRECTORY,
                UNSAFE_DLL,
            ]));
            if source.is_file() {
                if sha256_of(&source)? != UNSAFE_DLL_SHA256 {
                    return Err(RawError::new(format!(
                        "Сборка LiveSplit повреждена: {UNSAFE_DLL}"
                    )));
                }
                let temporary =
                    PathBuf::from(format!("{}.{}.tmp", text(&target), std::process::id()));
                let copied = node_fs::copy_file(&source, &temporary).and_then(|()| {
                    std::fs::rename(&temporary, &target).map_err(|error| {
                        RawError::fs_with_dest(&error, "rename", &temporary, Some(&target))
                    })
                });
                let _ = std::fs::remove_file(&temporary);
                copied?;
                repaired.push(UNSAFE_DLL.to_owned());
            }
        }
    }

    Ok(repaired)
}

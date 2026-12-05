//! Установка и обновление нативной Linux-среды Ghosting Mod: Renewed (`<install>-linux`).

use super::GameDeliveryService;
use crate::archive_service::{ExtractOptions, InspectArgs};
use crate::errors::{Code, DeliveryError, Failure};
use crate::http_client::RequestOptions;
use crate::js_value as jv;
use crate::linux_runtime as lr;
use crate::semver;
use crate::timing::iso_from_ms;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const GAME_ID: &str = lr::GAME_ID;

struct Cleanup<'a> {
    zone: &'a Path,
    staging: &'a Path,
    archive: Option<PathBuf>,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        lr::cleanup_staging(self.zone, self.staging, self.archive.as_deref());
    }
}

impl GameDeliveryService {
    /// Синхронизирует `<install>-linux` для `ghosting-renewed` из подписанного канала
    /// `ghosting-renewed/linux/stable.json`. На других ОС и для других игр возвращает `skipped`.
    pub async fn sync_linux_runtime(&self, game_id: &str) -> Result<Value, Failure> {
        if !cfg!(target_os = "linux") || game_id != GAME_ID {
            return Ok(json!({"status": "skipped"}));
        }
        self.assert_game_not_running(game_id)?;
        let _slot = self.reserve_slot(game_id, "linux-runtime")?;
        self.sync_linux_runtime_inner(game_id).await
    }

    pub(super) async fn sync_linux_runtime_best_effort(&self, game_id: &str) {
        if !cfg!(target_os = "linux") || game_id != GAME_ID {
            return;
        }
        if let Err(error) = self.sync_linux_runtime_inner(game_id).await {
            self.logger.warn(&format!(
                "[linux-runtime] не удалось подготовить нативную сборку {game_id}: {}",
                super::message_of(&error)
            ));
        }
    }

    async fn sync_linux_runtime_inner(&self, game_id: &str) -> Result<Value, Failure> {
        let Some((channel_url, key_strings)) =
            lr::resolve_channel_source(&self.env, self.channel_service.is_some())
        else {
            return Ok(json!({"status": "skipped", "reason": "channel-disabled"}));
        };

        let installed = self.installed_of(game_id)?;
        let install_path = PathBuf::from(jv::template(jv::prop(&installed, "installPath")));
        let linux_root = lr::target_dir(&install_path);

        let manifest_json = match self
            .http
            .get_json(
                &channel_url,
                &RequestOptions {
                    timeout: Some(Duration::from_secs(10)),
                    ..RequestOptions::default()
                },
                None,
            )
            .await
        {
            Ok(value) => value,
            Err(error) if lr::is_runtime_complete(&linux_root) => {
                self.logger.warn(&format!(
                    "[linux-runtime] канал недоступен ({}); используется локальная сборка {}",
                    super::message_of(&error),
                    linux_root.display()
                ));
                lr::link_shared_assets(&install_path, &linux_root)?;
                return Ok(json!({"status": "offline-fallback"}));
            }
            Err(error) => return Err(error),
        };

        let manifest =
            lr::validate_manifest(&manifest_json, self.env.is_production(), &key_strings)?;

        let installed_ver = lr::installed_version(&linux_root);
        let up_to_date = lr::is_runtime_complete(&linux_root)
            && installed_ver
                .as_deref()
                .is_some_and(|v| !semver::lt(v, &manifest.version));
        if up_to_date {
            lr::link_shared_assets(&install_path, &linux_root)?;
            return Ok(json!({
                "status": "up-to-date",
                "version": manifest.version,
                "installPath": linux_root.to_string_lossy(),
            }));
        }

        self.logger.info(&format!(
            "[linux-runtime] загрузка нативной среды {GAME_ID} {} в {}",
            manifest.version,
            linux_root.display()
        ));

        let download = match self
            .download_with_fallback(
                game_id,
                &manifest.providers,
                &manifest.filename,
                Some(&json!(manifest.size)),
                Some(&json!(manifest.sha256)),
                "Источник нативной Linux-среды выключен",
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error) if lr::is_runtime_complete(&linux_root) => {
                self.logger.warn(&format!(
                    "[linux-runtime] не удалось скачать {} ({}); используется локальная сборка",
                    manifest.version,
                    super::message_of(&error)
                ));
                lr::link_shared_assets(&install_path, &linux_root)?;
                return Ok(json!({"status": "offline-fallback"}));
            }
            Err(error) => return Err(error),
        };

        if !jv::is_str(jv::prop(&download, "status"), "completed") {
            return Ok(download);
        }

        let archive_path = PathBuf::from(jv::template(jv::prop(&download, "filePath")));
        self.ensure_layout()?;
        let staging = self
            .paths
            .staging
            .join(format!("{GAME_ID}-linux-runtime-{}", (self.clock)()));
        let _cleanup = Cleanup {
            zone: &self.paths.staging,
            staging: &staging,
            archive: Some(archive_path.clone()),
        };

        self.archive_service
            .inspect(
                &archive_path,
                &InspectArgs {
                    max_entries: Some(lr::MAX_ENTRIES),
                    max_uncompressed_size: Some(lr::MAX_UNCOMPRESSED_SIZE),
                    root_prefix: None,
                },
            )
            .await?;

        self.archive_service
            .extract(&archive_path, &staging, ExtractOptions::default())
            .await?;

        let now_iso = iso_from_ms((self.clock)());
        lr::apply_extracted_runtime(
            &install_path,
            &linux_root,
            &staging,
            &manifest.version,
            &manifest.sha256,
            &now_iso,
        )?;

        if !lr::is_runtime_complete(&linux_root) {
            return Err(DeliveryError::new(
                Code::InstallFailed,
                "После установки Linux-среды отсутствуют обязательные бинарники",
            )
            .into());
        }

        self.logger.info(&format!(
            "[linux-runtime] установлена нативная среда {GAME_ID} {} в {}",
            manifest.version,
            linux_root.display()
        ));

        Ok(json!({
            "status": "installed",
            "version": manifest.version,
            "installPath": linux_root.to_string_lossy(),
        }))
    }
}

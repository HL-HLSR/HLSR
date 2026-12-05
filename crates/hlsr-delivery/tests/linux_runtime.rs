//! Нативная Linux-среда для `ghosting-renewed`: проверка подписи канала, загрузка/распаковка
//! `<install>-linux`, сохранение пользовательских данных, симлинки общих ресурсов и оффлайн-фолбэк.

mod support;

use hlsr_core::json_store::read_json_safe;
use hlsr_core::paths::Resources;
use hlsr_delivery::archive_service::{ArchiveService, CreateOptions};
use hlsr_delivery::environment::Environment;
use hlsr_delivery::feature_flag;
use hlsr_delivery::game_delivery_service::{GameDeliveryService, ServiceOptions};
use hlsr_delivery::install_service::InstallTarget;
use hlsr_delivery::linux_runtime;
use hlsr_delivery::manifest_signing::{self, generate_key_pair};
use hlsr_delivery::manifests;
use hlsr_delivery::paths::game_install_path;
use hlsr_delivery::ports::MemoryLogger;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use support::http::start_server;
use support::sha256_hex;

fn put(root: &Path, relative: &str, text: &str) {
    let file = root.join(relative);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

#[test]
fn target_dir_picks_sibling_for_windows_install_and_self_for_standalone_linux() {
    let tmp = tempfile::tempdir().unwrap();
    let win = tmp.path().join("Games/ghosting-renewed");
    put(&win, "hl2.exe", "MZ");
    assert_eq!(
        linux_runtime::target_dir(&win),
        tmp.path().join("Games/ghosting-renewed-linux")
    );

    let native = tmp.path().join("Games/custom-linux");
    put(&native, "hl2_linux", "ELF");
    assert_eq!(linux_runtime::target_dir(&native), native);
}

#[test]
fn validate_manifest_rejects_bad_signature_and_bad_url() {
    let keys = generate_key_pair();
    let other_keys = generate_key_pair();
    let raw = json!({
        "schemaVersion": 1,
        "gameId": "ghosting-renewed",
        "platform": "linux",
        "channel": "stable",
        "version": "1.0.14-linux.1",
        "publishedAt": "2026-12-01T00:00:00.000Z",
        "archive": {
            "filename": "ghosting-renewed-linux-1.0.14-linux.1.7z",
            "size": 123,
            "sha256": "a".repeat(64),
            "providers": [
                {
                    "id": "primary",
                    "type": "https-direct",
                    "status": "permanent",
                    "priority": 10,
                    "url": "https://hlsr.pro/downloads/ghosting-renewed/linux/1.0.14-linux.1/ghosting-renewed-linux-1.0.14-linux.1.7z"
                }
            ]
        }
    });
    let signed = Value::Object(
        manifest_signing::attach(raw.as_object().unwrap(), &keys.private_key_pem).unwrap(),
    );

    assert!(
        linux_runtime::validate_manifest(&signed, true, std::slice::from_ref(&keys.public_key_pem))
            .is_ok()
    );
    assert!(
        linux_runtime::validate_manifest(
            &signed,
            true,
            std::slice::from_ref(&other_keys.public_key_pem)
        )
        .is_err()
    );

    let local_raw = json!({
        "schemaVersion": 1,
        "gameId": "ghosting-renewed",
        "platform": "linux",
        "channel": "stable",
        "version": "1.0.14-linux.1",
        "publishedAt": "2026-12-01T00:00:00.000Z",
        "archive": {
            "filename": "runtime.7z",
            "size": 123,
            "sha256": "a".repeat(64),
            "providers": [
                {
                    "id": "local",
                    "type": "https-direct",
                    "status": "permanent",
                    "priority": 10,
                    "url": "http://127.0.0.1:8080/runtime.7z"
                }
            ]
        }
    });
    let local_signed = Value::Object(
        manifest_signing::attach(local_raw.as_object().unwrap(), &keys.private_key_pem).unwrap(),
    );
    assert!(
        linux_runtime::validate_manifest(
            &local_signed,
            false,
            std::slice::from_ref(&keys.public_key_pem)
        )
        .is_ok()
    );
    assert!(
        linux_runtime::validate_manifest(
            &local_signed,
            true,
            std::slice::from_ref(&keys.public_key_pem)
        )
        .is_err()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sync_linux_runtime_installs_preserves_user_data_and_links_shared_assets() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let payload_dir = tmp.path().join("payload");
    let required_files = [
        ("hl2_linux", "#!/bin/sh\necho hl2\n"),
        ("hl2.sh", "#!/bin/sh\n"),
        ("dxvk.conf", "d3d9.cachedWriteOnlyBuffers = True\n"),
        ("steam_appid.txt", "243730\n"),
        ("bin/engine.so", "ELF-ENGINE"),
        ("bin/libtogl_opengl.so", "ELF-OGL"),
        ("ghostingmod/bin/client.so", "ELF-CLIENT-NEW"),
        ("ghostingmod/bin/server.so", "ELF-SERVER-NEW"),
        ("ghostingmod/bin/ghosting_verify.so", "ELF-VERIFY-NEW"),
        ("ghostingmod/bin/sourceoptimizetool.so", "ELF-SGT-NEW"),
        ("bin/episodic/client.so", "ELF-EP-CLIENT"),
        ("bin/episodic/server.so", "ELF-EP-SERVER"),
        ("bin/episodic/ghosting_verify.so", "ELF-EP-VERIFY"),
        ("bin/episodic/sourceoptimizetool.so", "ELF-EP-SGT"),
    ];
    for (rel, body) in required_files {
        put(&payload_dir, rel, body);
    }

    let archive_path = tmp.path().join("ghosting-renewed-linux-1.0.14-linux.1.7z");
    let archive_service = ArchiveService::new(
        Resources::detect().sevenzip(),
        Arc::new(MemoryLogger::default()),
    );
    let file_list: Vec<String> = required_files
        .iter()
        .map(|(p, _)| (*p).to_owned())
        .collect();
    archive_service
        .create(
            &archive_path,
            CreateOptions {
                cwd: Some(payload_dir.clone()),
                files: file_list,
                threads: Some(1.0),
                ..CreateOptions::default()
            },
        )
        .await
        .unwrap();

    let archive_bytes = std::fs::read(&archive_path).unwrap();
    let archive_hex: String = archive_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let archive_sha = sha256_hex(&archive_bytes);

    let keys = generate_key_pair();
    let requests: support::http::RequestLog = Arc::new(Mutex::new(Vec::new()));
    let server = start_server("linux-runtime", requests).await;
    let unsigned = json!({
        "schemaVersion": 1,
        "gameId": "ghosting-renewed",
        "platform": "linux",
        "channel": "stable",
        "version": "1.0.14-linux.1",
        "publishedAt": "2026-12-01T00:00:00.000Z",
        "archive": {
            "filename": "ghosting-renewed-linux-1.0.14-linux.1.7z",
            "size": archive_bytes.len(),
            "sha256": archive_sha,
            "providers": [
                {
                    "id": "test-local",
                    "type": "local-http",
                    "status": "permanent",
                    "priority": 10,
                    "url": format!("http://{}/runtime.7z", server.authority)
                }
            ]
        }
    });
    let signed = Value::Object(
        manifest_signing::attach(unsigned.as_object().unwrap(), &keys.private_key_pem).unwrap(),
    );

    {
        let mut routes = server.routes.lock().unwrap();
        routes.insert(
            "/stable.json".to_owned(),
            json!([{"status": 200, "body": signed.to_string()}]),
        );
        routes.insert(
            "/runtime.7z".to_owned(),
            json!([{"status": 200, "bodyHex": archive_hex}]),
        );
    }

    let library = tmp.path().join("library");
    let env = Environment::new(
        [
            (feature_flag::FLAG.to_owned(), "1".to_owned()),
            (feature_flag::LOCAL_HTTP_FLAG.to_owned(), "1".to_owned()),
            (
                linux_runtime::CHANNEL_URL_ENV.to_owned(),
                format!("http://{}/stable.json", server.authority),
            ),
            (
                linux_runtime::CHANNEL_KEY_ENV.to_owned(),
                keys.public_key_pem.clone(),
            ),
        ],
        false,
    );
    let service = GameDeliveryService::new(ServiceOptions {
        library_path: library.to_string_lossy().into_owned(),
        launcher_version: Some("0.5.3".to_owned()),
        env: Some(env),
        archive_service: Some(archive_service),
        logger: Some(Arc::new(MemoryLogger::default())),
        ..ServiceOptions::default()
    })
    .unwrap();

    let install_path = game_install_path(service.paths(), "ghosting-renewed").unwrap();
    put(&install_path, "hl2.exe", "MZ");
    put(&install_path, "ghostingmod/ghostingmod_pak.vpk", "VPK");
    put(
        &install_path,
        "ghostingmod/maps/d1_trainstation_01.bsp",
        "BSP",
    );
    put(&install_path, "hl2/hl2_misc_000.vpk", "VPK2");
    put(&install_path, "mapbase_shared/shared_misc/test.txt", "MB");
    put(&install_path, "platform/config/dialog.res", "PF");
    service
        .install_service()
        .write_installed(
            &InstallTarget {
                game_id: "ghosting-renewed".to_owned(),
                version: json!("1.0.14"),
                install_path: install_path.clone(),
                staging_path: install_path.clone(),
                published_at: Some("2026-11-20T00:00:00.000Z".to_owned()),
                manifest_sha256: None,
            },
            json!("a".repeat(64)),
            None,
        )
        .unwrap();

    // Игрок уже положил сейвы/демки/конфиги в ghosting-renewed-linux до обновления.
    let linux_root = install_path.with_file_name("ghosting-renewed-linux");
    put(&linux_root, "ghostingmod/SAVE/quick.sav", "KEEP-SAVE");
    put(&linux_root, "ghostingmod/demos/run1.dem", "KEEP-DEMO");
    put(&linux_root, "ghostingmod/cfg/config.cfg", "KEEP-CFG");

    let first = service
        .sync_linux_runtime("ghosting-renewed")
        .await
        .unwrap();
    assert_eq!(first["status"], "installed");
    assert_eq!(first["version"], "1.0.14-linux.1");
    assert_eq!(
        manifests::native_linux_root(&install_path),
        Some(linux_root.clone())
    );

    // Пользовательские файлы не тронуты, бинарники обновились и исполняемы, симлинки проброшены.
    assert_eq!(
        std::fs::read_to_string(linux_root.join("ghostingmod/SAVE/quick.sav")).unwrap(),
        "KEEP-SAVE"
    );
    assert_eq!(
        std::fs::read_to_string(linux_root.join("ghostingmod/demos/run1.dem")).unwrap(),
        "KEEP-DEMO"
    );
    assert_eq!(
        std::fs::read_to_string(linux_root.join("ghostingmod/cfg/config.cfg")).unwrap(),
        "KEEP-CFG"
    );
    assert_eq!(
        std::fs::read_to_string(linux_root.join("ghostingmod/bin/ghosting_verify.so")).unwrap(),
        "ELF-VERIFY-NEW"
    );
    assert_ne!(
        std::fs::metadata(linux_root.join("hl2_linux"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    assert!(
        std::fs::symlink_metadata(linux_root.join("ghostingmod/maps"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        std::fs::symlink_metadata(linux_root.join("bin/opengl/libtogl.so"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let marker = read_json_safe(&linux_root.join(linux_runtime::MARKER));
    assert_eq!(marker["version"], "1.0.14-linux.1");

    // Повторный вызов видит актуальную сборку без повторной скачки архива.
    {
        let mut routes = server.routes.lock().unwrap();
        routes.insert(
            "/runtime.7z".to_owned(),
            json!([{"status": 500, "body": "must not download"}]),
        );
    }
    let second = service
        .sync_linux_runtime("ghosting-renewed")
        .await
        .unwrap();
    assert_eq!(second["status"], "up-to-date");

    // Если канал недоступен, а локальная сборка цела — срабатывает оффлайн-фолбэк.
    {
        let mut routes = server.routes.lock().unwrap();
        routes.insert(
            "/stable.json".to_owned(),
            json!([{"status": 503, "body": "offline"}]),
        );
    }
    let fallback = service
        .sync_linux_runtime("ghosting-renewed")
        .await
        .unwrap();
    assert_eq!(fallback["status"], "offline-fallback");
    let _ = Map::new();
}

#[cfg(target_os = "linux")]
#[test]
fn apply_runtime_detaches_directory_symlinks_and_merges_resources_without_case_twins() {
    let tmp = tempfile::tempdir().unwrap();
    let win = tmp.path().join("ghosting-renewed");
    let linux = tmp.path().join("ghosting-renewed-linux");
    let staged = tmp.path().join("staged");

    put(&win, "hl2.exe", "MZ");
    put(
        &win,
        "ghostingmod/resource/ClientScheme.res",
        "WIN-OLD-SCHEME",
    );
    put(&win, "ghostingmod/resource/gamemenu.res", "WIN-GAMEMENU");
    put(&win, "ghostingmod/resource/gameui_russian.txt", "WIN-RU");
    put(&win, "ghostingmod/resource/ui/basechat.res", "WIN-CHAT");

    // Имитируем прежнюю 1.0.14-linux.1, где `ghostingmod/resource` был симлинком в Windows-папку.
    std::fs::create_dir_all(linux.join("ghostingmod")).unwrap();
    std::os::unix::fs::symlink(
        win.join("ghostingmod/resource"),
        linux.join("ghostingmod/resource"),
    )
    .unwrap();

    for (rel, body) in [
        ("hl2_linux", "ELF"),
        ("bin/engine.so", "ENG"),
        ("ghostingmod/bin/client.so", "CL"),
        ("ghostingmod/bin/server.so", "SV"),
        ("ghostingmod/bin/ghosting_verify.so", "GV"),
        ("ghostingmod/bin/sourceoptimizetool.so", "SGT"),
        ("bin/episodic/client.so", "EP-CL"),
        ("bin/episodic/server.so", "EP-SV"),
        ("bin/episodic/ghosting_verify.so", "EP-GV"),
        ("bin/episodic/sourceoptimizetool.so", "EP-SGT"),
        ("ghostingmod/resource/ClientScheme.res", "LINUX-20TH-SCHEME"),
        ("ghostingmod/resource/GameMenu.res", "LINUX-GAMEMENU"),
        ("ghostingmod/resource/gordin-regular.ttf", "FONT"),
        ("ghostingmod/resource/ui/BaseChat.res", "LINUX-CHAT"),
    ] {
        put(&staged, rel, body);
    }

    linux_runtime::apply_extracted_runtime(
        &win,
        &linux,
        &staged,
        "1.0.14-linux.2",
        &"b".repeat(64),
        "2026-12-01T12:00:00.000Z",
    )
    .unwrap();

    // Windows-папка не должна быть перезаписана Linux-файлами.
    assert_eq!(
        std::fs::read_to_string(win.join("ghostingmod/resource/ClientScheme.res")).unwrap(),
        "WIN-OLD-SCHEME"
    );
    // `ghostingmod/resource` в Linux теперь реальный каталог с обновлёнными файлами и симлинком на локализацию.
    assert!(
        !std::fs::symlink_metadata(linux.join("ghostingmod/resource"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/resource/ClientScheme.res")).unwrap(),
        "LINUX-20TH-SCHEME"
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/resource/gameui_russian.txt")).unwrap(),
        "WIN-RU"
    );
    assert!(
        std::fs::symlink_metadata(linux.join("ghostingmod/resource/gameui_russian.txt"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // Двойника по регистру `gamemenu.res` и `ui/basechat.res` рядом с `GameMenu.res` и `ui/BaseChat.res` нет.
    assert!(!linux.join("ghostingmod/resource/gamemenu.res").exists());
    assert!(!linux.join("ghostingmod/resource/ui/basechat.res").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn apply_runtime_updates_managed_mod_cfgs_while_preserving_user_cfgs() {
    let tmp = tempfile::tempdir().unwrap();
    let win = tmp.path().join("ghosting-renewed");
    let linux = tmp.path().join("ghosting-renewed-linux");
    let staged = tmp.path().join("staged");

    put(&win, "hl2.exe", "MZ");
    put(
        &win,
        "episodic/cfg/sourceoptimizetool_fast.cfg",
        "WIN-OLD-FAST",
    );

    // Пользовательские конфиги и старые служебные конфиги / симлинки уже лежат в linux_root.
    put(&linux, "ghostingmod/cfg/config.cfg", "USER-CONFIG");
    put(&linux, "ghostingmod/cfg/autoexec.cfg", "USER-AUTOEXEC");
    put(&linux, "ghostingmod/cfg/gh_serverlist.txt", "USER-SERVERS");
    put(&linux, "ghostingmod/cfg/valve.rc", "OLD-VALVE-RC");
    std::fs::create_dir_all(linux.join("episodic/cfg")).unwrap();
    std::os::unix::fs::symlink(
        win.join("episodic/cfg/sourceoptimizetool_fast.cfg"),
        linux.join("episodic/cfg/sourceoptimizetool_fast.cfg"),
    )
    .unwrap();

    for (rel, body) in [
        ("hl2_linux", "ELF"),
        ("bin/engine.so", "ENG"),
        ("ghostingmod/bin/client.so", "CL"),
        ("ghostingmod/bin/server.so", "SV"),
        ("ghostingmod/bin/ghosting_verify.so", "GV"),
        ("ghostingmod/bin/sourceoptimizetool.so", "SGT"),
        ("bin/episodic/client.so", "EP-CL"),
        ("bin/episodic/server.so", "EP-SV"),
        ("bin/episodic/ghosting_verify.so", "EP-GV"),
        ("bin/episodic/sourceoptimizetool.so", "EP-SGT"),
        ("ghostingmod/cfg/valve.rc", "NEW-VALVE-RC"),
        (
            "ghostingmod/cfg/sourceoptimizetool_autoload.cfg",
            "NEW-AUTO",
        ),
        ("ghostingmod/cfg/sourceoptimizetool_fast.cfg", "NEW-FAST"),
        (
            "ghostingmod/cfg/sourceghostingtool_autoload.cfg",
            "NEW-SG-AUTO",
        ),
        ("ghostingmod/cfg/sourceghostingtool_fast.cfg", "NEW-SG-FAST"),
        // Даже если в архиве случайно окажутся пользовательские конфиги — они не должны затереть игрока.
        ("ghostingmod/cfg/config.cfg", "ARCHIVE-CONFIG"),
        ("ghostingmod/cfg/autoexec.cfg", "ARCHIVE-AUTOEXEC"),
        ("ghostingmod/cfg/gh_serverlist.txt", "ARCHIVE-SERVERS"),
        ("episodic/cfg/valve.rc", "EP-VALVE-RC"),
        ("episodic/cfg/sourceoptimizetool_fast.cfg", "EP-NEW-FAST"),
    ] {
        put(&staged, rel, body);
    }

    linux_runtime::apply_extracted_runtime(
        &win,
        &linux,
        &staged,
        "1.0.14-linux.7",
        &"c".repeat(64),
        "2026-12-05T09:00:00.000Z",
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/cfg/valve.rc")).unwrap(),
        "NEW-VALVE-RC"
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/cfg/sourceoptimizetool_fast.cfg")).unwrap(),
        "NEW-FAST"
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/cfg/sourceghostingtool_fast.cfg")).unwrap(),
        "NEW-SG-FAST"
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("episodic/cfg/valve.rc")).unwrap(),
        "EP-VALVE-RC"
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("episodic/cfg/sourceoptimizetool_fast.cfg")).unwrap(),
        "EP-NEW-FAST"
    );
    assert!(
        !std::fs::symlink_metadata(linux.join("episodic/cfg/sourceoptimizetool_fast.cfg"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // Файл в Windows-установке не тронут.
    assert_eq!(
        std::fs::read_to_string(win.join("episodic/cfg/sourceoptimizetool_fast.cfg")).unwrap(),
        "WIN-OLD-FAST"
    );
    // Пользовательские конфиги игрока сохранены.
    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/cfg/config.cfg")).unwrap(),
        "USER-CONFIG"
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/cfg/autoexec.cfg")).unwrap(),
        "USER-AUTOEXEC"
    );
    assert_eq!(
        std::fs::read_to_string(linux.join("ghostingmod/cfg/gh_serverlist.txt")).unwrap(),
        "USER-SERVERS"
    );
}

#[test]
fn effective_game_root_prefers_native_linux_root_only_for_linux_native_games() {
    let tmp = tempfile::tempdir().unwrap();
    let win = tmp.path().join("Games/ghosting-renewed");
    let linux = tmp.path().join("Games/ghosting-renewed-linux");
    put(&win, "hl2.exe", "MZ");

    // Пока `-linux` не установлен, используется базовый `install_path`.
    assert_eq!(
        manifests::effective_game_root("ghosting-renewed", &win, hlsr_core::js::Platform::Linux),
        win
    );

    // После появления `ghosting-renewed-linux/hl2_linux` Linux берёт его для пользовательских данных.
    put(&linux, "hl2_linux", "ELF");
    assert_eq!(
        manifests::effective_game_root("ghosting-renewed", &win, hlsr_core::js::Platform::Linux),
        linux
    );
    // На Windows и для не-нативных игр всегда возвращается исходный `install_path`.
    assert_eq!(
        manifests::effective_game_root("ghosting-renewed", &win, hlsr_core::js::Platform::Win32),
        win
    );
    assert_eq!(
        manifests::effective_game_root("hl2-4260", &win, hlsr_core::js::Platform::Linux),
        win
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn delivery_api_and_game_actions_use_native_linux_root_for_user_data() {
    use hlsr_delivery::api::{ApiOptions, ApiPorts, DeliveryApi, Parts};
    use hlsr_delivery::game_actions::{GameActions, LauncherIdentity};
    use hlsr_delivery::ports::{
        NoDialogs, NoShell, Shell, ShortcutLink, SilentNotifier, SystemFreeSpace, SystemRegistry,
    };

    struct StubShell {
        opened: Mutex<Vec<std::path::PathBuf>>,
    }
    impl Shell for StubShell {
        fn open_path<'a>(
            &'a self,
            path: &'a Path,
        ) -> hlsr_delivery::providers::BoxFuture<'a, String> {
            self.opened.lock().unwrap().push(path.to_path_buf());
            Box::pin(async { String::new() })
        }
        fn show_item_in_folder(&self, _path: &Path) {}
        fn open_external(&self, _url: &str) -> Result<(), String> {
            Ok(())
        }
        fn write_shortcut_link(&self, _link: &Path, _target: &ShortcutLink) -> bool {
            true
        }
        fn read_shortcut_link(&self, _link: &Path) -> Result<ShortcutLink, String> {
            Err("unsupported".to_owned())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("library");
    let service = GameDeliveryService::new(ServiceOptions {
        library_path: library.to_string_lossy().into_owned(),
        launcher_version: Some("0.5.3".to_owned()),
        logger: Some(Arc::new(MemoryLogger::default())),
        ..ServiceOptions::default()
    })
    .unwrap();
    let install_path = game_install_path(service.paths(), "ghosting-renewed").unwrap();
    let linux_root = install_path.with_file_name("ghosting-renewed-linux");
    put(&install_path, "hl2.exe", "MZ");
    put(&install_path, "ghostingmod/runs/old_win.run", "WIN");
    put(&linux_root, "hl2_linux", "ELF");
    put(&linux_root, "ghostingmod/runs/native_run.run", "LINUX");
    put(&linux_root, "ghostingmod/demos/native_demo.dem", "DEMO");
    put(&linux_root, "ghostingmod/cfg/autoexec.cfg", "fps_max 300\n");

    service
        .install_service()
        .write_installed(
            &InstallTarget {
                game_id: "ghosting-renewed".to_owned(),
                version: json!("1.0.14"),
                install_path: install_path.clone(),
                staging_path: install_path.clone(),
                published_at: Some("2026-11-20T00:00:00.000Z".to_owned()),
                manifest_sha256: None,
            },
            json!("a".repeat(64)),
            None,
        )
        .unwrap();

    let api = DeliveryApi::with_parts(
        ApiOptions {
            library_path: library.to_string_lossy().into_owned(),
            launcher_version: "0.5.3".to_owned(),
            user_data_path: None,
            env: Environment::new(std::iter::empty::<(String, String)>(), false),
            desktop: tmp.path().join("Desktop"),
            launcher: LauncherIdentity::default(),
            ports: ApiPorts {
                logger: Arc::new(MemoryLogger::default()),
                notifier: Arc::new(SilentNotifier),
                telemetry: None,
                presence: None,
                overlay: None,
                dialogs: Arc::new(NoDialogs),
                shell: Arc::new(NoShell),
                registry: Arc::new(SystemRegistry),
                free_space: Arc::new(SystemFreeSpace),
                proton_prefix: None,
            },
            clock: None,
            factory: None,
            download_settings: None,
            library_store: None,
            schedule_updates: false,
        },
        Parts {
            service: service.clone(),
            tools: None,
            practice_saves: None,
        },
    );

    let runs = api.game_runs_list(&json!("ghosting-renewed"));
    assert_eq!(runs["status"], "ok");
    let run_names: Vec<&str> = runs["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert_eq!(run_names, vec!["native_run.run"]);

    let cfg_info = api.game_config_info(&json!("ghosting-renewed"), &Value::Null);
    assert_eq!(cfg_info["status"], "ok");
    assert_eq!(
        cfg_info["path"].as_str().unwrap(),
        linux_root.join("ghostingmod/cfg").to_string_lossy()
    );

    let demos = api.game_demos_list(&json!("ghosting-renewed"));
    assert_eq!(demos["status"], "ok");
    assert_eq!(demos["demos"].as_array().unwrap().len(), 1);

    let shell = Arc::new(StubShell {
        opened: Mutex::new(Vec::new()),
    });
    let actions = GameActions::new(
        service.paths().clone(),
        shell.clone(),
        tmp.path().join("Desktop"),
        LauncherIdentity::default(),
        Arc::new(MemoryLogger::default()),
    );
    let opened_game = actions
        .open_game_folder(&json!("ghosting-renewed"))
        .await
        .unwrap();
    assert_eq!(
        opened_game["opened"].as_str().unwrap(),
        linux_root.to_string_lossy()
    );
    let opened_shots = actions
        .open_screenshots_folder(&json!("ghosting-renewed"), None)
        .await
        .unwrap();
    assert_eq!(
        opened_shots["opened"].as_str().unwrap(),
        linux_root.join("ghostingmod/screenshots").to_string_lossy()
    );
}

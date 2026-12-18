//! Тесты менеджера модулей на фейковом сервере (без интернета).

mod common;

use common::*;
use fc_master::modules::*;

#[tokio::test]
async fn install_flat_and_nested_archives() {
    let srv = FakeServer::start().await;
    let data = temp_data();
    let flat = srv.publish("flat-mod", "1.0.0", false, &[("scripts/main.js", b"//flat"), ("art/a.webp", b"img")]);
    let nested = srv.publish("nested-mod", "2.0.0", true, &[("main.js", b"//nested")]);

    let progress = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let p = progress.clone();
    let m = install_from_manifest(data.path(), &flat, move |done, total| p.lock().unwrap().push((done, total)))
        .await
        .unwrap();
    assert_eq!(m.id, "flat-mod");
    assert_eq!(m.version, "1.0.0");
    assert!(m.enabled);
    assert_eq!(m.compat_minimum.as_deref(), Some("13"));
    assert_eq!(m.compat_verified.as_deref(), Some("13.351"));
    let dir = data.path().join("Data/modules/flat-mod");
    assert_eq!(std::fs::read(dir.join("scripts/main.js")).unwrap(), b"//flat");
    assert!(dir.join("art/a.webp").is_file());
    let last = *progress.lock().unwrap().last().unwrap();
    assert!(last.0 > 0, "прогресс должен расти: {last:?}");

    let m = install_from_manifest(data.path(), &nested, |_, _| {}).await.unwrap();
    assert_eq!(m.id, "nested-mod");
    let dir = data.path().join("Data/modules/nested-mod");
    assert!(dir.join("module.json").is_file());
    assert_eq!(std::fs::read(dir.join("main.js")).unwrap(), b"//nested");

    let list = list_modules(data.path()).unwrap();
    assert_eq!(list.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["flat-mod", "nested-mod"]);
    assert!(leftovers(&data.path().join("Data/modules")).is_empty());
}

#[tokio::test]
async fn update_and_check_updates() {
    let srv = FakeServer::start().await;
    let data = temp_data();
    let url = srv.publish("upd", "1.9.0", false, &[("old-only.txt", b"old"), ("main.js", b"v1")]);
    install_from_manifest(data.path(), &url, |_, _| {}).await.unwrap();
    assert!(check_updates(data.path()).await.unwrap().is_empty());

    // Новая версия: числовое сравнение 1.10.0 > 1.9.0.
    srv.publish("upd", "1.10.0", true, &[("main.js", b"v2")]);
    let ups = check_updates(data.path()).await.unwrap();
    assert_eq!(ups, vec![UpdateInfo { id: "upd".into(), installed: "1.9.0".into(), available: "1.10.0".into() }]);

    let m = update_module(data.path(), "upd").await.unwrap();
    assert_eq!(m.version, "1.10.0");
    let dir = data.path().join("Data/modules/upd");
    assert_eq!(std::fs::read(dir.join("main.js")).unwrap(), b"v2");
    assert!(!dir.join("old-only.txt").exists(), "файлы старой версии должны уйти");
    assert!(check_updates(data.path()).await.unwrap().is_empty());
    assert!(leftovers(&data.path().join("Data/modules")).is_empty());
}

#[tokio::test]
async fn broken_zip_keeps_old_version() {
    let srv = FakeServer::start().await;
    let data = temp_data();
    let url = srv.publish("keep", "1.0.0", false, &[("main.js", b"v1")]);
    install_from_manifest(data.path(), &url, |_, _| {}).await.unwrap();

    // Манифест новой версии ссылается на мусор вместо zip.
    let download = srv.url("/keep/broken.zip");
    srv.set("/keep/module.json", module_json("keep", "2.0.0", Some(&url), Some(&download)));
    srv.set("/keep/broken.zip", b"PK\x03\x04 not a real zip archive".to_vec());
    let err = update_module(data.path(), "keep").await.unwrap_err().to_string();
    assert!(err.contains("zip") || err.contains("Архив"), "{err}");

    let list = list_modules(data.path()).unwrap();
    assert_eq!(list[0].version, "1.0.0");
    assert_eq!(std::fs::read(data.path().join("Data/modules/keep/main.js")).unwrap(), b"v1");
    assert!(leftovers(&data.path().join("Data/modules")).is_empty());

    // Ссылка download отдаёт 404 — тоже понятная ошибка, старая версия цела.
    srv.set("/keep/module.json", module_json("keep", "2.0.0", Some(&url), Some(&srv.url("/keep/none.zip"))));
    let err = update_module(data.path(), "keep").await.unwrap_err().to_string();
    assert!(err.contains("404"), "{err}");
    assert_eq!(list_modules(data.path()).unwrap()[0].version, "1.0.0");
}

#[tokio::test]
async fn id_mismatch_is_rejected() {
    let srv = FakeServer::start().await;
    let data = temp_data();
    let manifest = srv.url("/a/module.json");
    let download = srv.url("/a/a.zip");
    srv.set("/a/module.json", module_json("mod-a", "1.0.0", Some(&manifest), Some(&download)));
    let inner = module_json("mod-b", "1.0.0", None, None);
    srv.set("/a/a.zip", make_zip(&[("module.json".into(), inner.into_bytes())]));
    let err = install_from_manifest(data.path(), &manifest, |_, _| {}).await.unwrap_err().to_string();
    assert!(err.contains("mod-b") && err.contains("mod-a"), "{err}");
    assert!(list_modules(data.path()).unwrap().is_empty());
    assert!(leftovers(&data.path().join("Data/modules")).is_empty());
}

#[tokio::test]
async fn zip_slip_is_blocked() {
    let srv = FakeServer::start().await;
    let data = temp_data();
    for (n, evil) in ["../evil.txt", "../../evil2.txt", "/abs-evil.txt", "C:/evil3.txt", "sub/../../evil4.txt"].iter().enumerate() {
        let id = format!("slip{n}");
        let manifest = srv.url(&format!("/{id}/module.json"));
        let download = srv.url(&format!("/{id}/x.zip"));
        srv.set(&format!("/{id}/module.json"), module_json(&id, "1.0.0", Some(&manifest), Some(&download)));
        let files = vec![
            ("module.json".to_string(), module_json(&id, "1.0.0", None, None).into_bytes()),
            (evil.to_string(), b"evil".to_vec()),
        ];
        srv.set(&format!("/{id}/x.zip"), make_zip(&files));
        let err = install_from_manifest(data.path(), &manifest, |_, _| {}).await.unwrap_err().to_string();
        assert!(err.contains("недопустимый путь"), "{evil}: {err}");
    }
    for f in ["evil.txt", "evil2.txt", "evil4.txt"] {
        assert!(!data.path().join("Data").join(f).exists());
        assert!(!data.path().join(f).exists());
        assert!(!data.path().join("Data/modules").join(f).exists());
    }
    assert!(list_modules(data.path()).unwrap().is_empty());
    assert!(leftovers(&data.path().join("Data/modules")).is_empty());
}

#[tokio::test]
async fn enable_disable_roundtrip() {
    let srv = FakeServer::start().await;
    let data = temp_data();
    let url = srv.publish("toggle", "1.0.0", false, &[]);
    install_from_manifest(data.path(), &url, |_, _| {}).await.unwrap();

    set_enabled(data.path(), "toggle", false).unwrap();
    assert!(!data.path().join("Data/modules/toggle").exists());
    assert!(data.path().join("Data/fc-disabled-modules/toggle/module.json").is_file());
    let m = &list_modules(data.path()).unwrap()[0];
    assert!(!m.enabled);

    // Обновление отключённого модуля оставляет его отключённым.
    srv.publish("toggle", "1.1.0", false, &[]);
    let m = update_module(data.path(), "toggle").await.unwrap();
    assert!(!m.enabled);
    assert_eq!(m.version, "1.1.0");
    assert!(!data.path().join("Data/modules/toggle").exists());

    set_enabled(data.path(), "toggle", false).unwrap(); // повторно — без ошибки
    set_enabled(data.path(), "toggle", true).unwrap();
    assert!(data.path().join("Data/modules/toggle/module.json").is_file());
    assert!(list_modules(data.path()).unwrap()[0].enabled);
    assert!(set_enabled(data.path(), "nope", true).is_err());
}

#[tokio::test]
async fn export_and_import_set() {
    let srv = FakeServer::start().await;
    let a = temp_data();
    let u1 = srv.publish("set-one", "1.0.0", false, &[]);
    let u2 = srv.publish("set-two", "2.0.0", true, &[]);
    install_from_manifest(a.path(), &u1, |_, _| {}).await.unwrap();
    install_from_manifest(a.path(), &u2, |_, _| {}).await.unwrap();
    set_enabled(a.path(), "set-two", false).unwrap();
    // Модуль без manifest — в набор не попадает.
    let manual = a.path().join("Data/modules/manual");
    std::fs::create_dir_all(&manual).unwrap();
    std::fs::write(manual.join("module.json"), module_json("manual", "0.1", None, None)).unwrap();

    let rep = export_set_report(a.path()).unwrap();
    assert_eq!(rep.skipped_no_manifest, vec!["manual".to_string()]);
    let set = export_set(a.path()).unwrap();
    assert_eq!(set.format, 1);
    assert_eq!(set.modules.len(), 2);
    assert_eq!(set.modules[1], ModuleSetEntry { id: "set-two".into(), manifest: u2.clone(), version: "2.0.0".into(), enabled: false });
    // Набор переживает сохранение в JSON.
    let set: ModuleSet = serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();

    // Во второй папке set-one уже стоит той же версии.
    let b = temp_data();
    install_from_manifest(b.path(), &u1, |_, _| {}).await.unwrap();
    let mut with_bad = set.clone();
    with_bad.modules.push(ModuleSetEntry { id: "no-link".into(), manifest: String::new(), version: "1".into(), enabled: true });
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let s = seen.clone();
    let rep = import_set(b.path(), &with_bad, move |id| s.lock().unwrap().push(id.to_string())).await.unwrap();
    assert_eq!(rep.installed, vec!["set-two".to_string()]);
    assert_eq!(rep.skipped, vec!["set-one".to_string()]);
    assert_eq!(rep.failed.len(), 1);
    assert_eq!(rep.failed[0].0, "no-link");
    assert_eq!(seen.lock().unwrap().len(), 3);
    let list = list_modules(b.path()).unwrap();
    let two = list.iter().find(|m| m.id == "set-two").unwrap();
    assert!(!two.enabled, "включение берётся из набора");

    // Повторный импорт ничего не ставит.
    let rep = import_set(b.path(), &set, |_| {}).await.unwrap();
    assert!(rep.installed.is_empty());
    assert_eq!(rep.skipped.len(), 2);

    let bad = ModuleSet { format: 99, modules: vec![] };
    assert!(import_set(b.path(), &bad, |_| {}).await.is_err());
}

#[test]
fn remove_goes_to_trash() {
    let data = temp_data();
    let dir = data.path().join("Data/modules/fc-master-trash-test");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("module.json"), module_json("fc-master-trash-test", "1.0", None, None)).unwrap();
    std::fs::write(dir.join("readme.txt"), "тест Foundry Client, можно удалить").unwrap();
    assert_eq!(list_modules(data.path()).unwrap().len(), 1);
    remove_module(data.path(), "fc-master-trash-test").unwrap();
    assert!(!dir.exists());
    assert!(list_modules(data.path()).unwrap().is_empty());
    assert!(remove_module(data.path(), "fc-master-trash-test").is_err());
    assert!(remove_module(data.path(), "../x").is_err());
}

#[test]
fn list_skips_broken_and_temp() {
    let data = temp_data();
    let m = data.path().join("Data/modules");
    std::fs::create_dir_all(m.join("broken")).unwrap();
    std::fs::write(m.join("broken/module.json"), "{ не json").unwrap();
    std::fs::create_dir_all(m.join(".fc-tmp-x-1")).unwrap();
    std::fs::write(m.join(".fc-tmp-x-1/module.json"), module_json("x", "1", None, None)).unwrap();
    std::fs::create_dir_all(m.join("empty")).unwrap();
    std::fs::write(m.join("README.txt"), "x").unwrap();
    std::fs::create_dir_all(m.join("bom")).unwrap();
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend(br#"{"id":"bom","title":"BOM","version":3}"#);
    std::fs::write(m.join("bom/module.json"), bytes).unwrap();
    let list = list_modules(data.path()).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].version, "3");
}

/// Будущие async-функции должны быть Send (их запускает Tauri).
#[allow(dead_code)]
fn futures_are_send() {
    fn is_send<T: Send>(_: T) {}
    let p = std::path::Path::new("x");
    is_send(install_from_manifest(p, "u", |_, _| {}));
    is_send(check_updates(p));
    is_send(update_module(p, "x"));
    let set = ModuleSet { format: 1, modules: vec![] };
    is_send(import_set(p, &set, |_| {}));
}

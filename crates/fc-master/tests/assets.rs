//! Тесты манифеста ассетов.

use std::path::Path;

use fc_master::assets::*;
use fc_proxy::manifest::{AssetManifest, MANIFEST_FILE};

fn write(root: &Path, rel: &str, body: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

#[test]
fn manifest_contents() {
    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("userdata");
    let d = data.join("Data");
    write(&d, "modules/m/art/a.webp", b"aaaa");
    write(&d, "modules/m/sfx/Звук roll.OGG", b"ogg");
    write(&d, "modules/m/main.js", b"js");
    write(&d, "modules/m/module.json", b"{}");
    write(&d, "modules/.fc-tmp-x-1/b.png", b"tmp");
    write(&d, "modules/.fc-old-x-1/b.png", b"old");
    write(&d, "fc-disabled-modules/off/c.png", b"off");
    write(&d, "worlds/w/scenes/map.jpg", b"map");
    write(&d, "worlds/w/.hidden/x.png", b"h");
    write(&d, "assets/.secret.png", b"h");
    write(&d, "icons/same.svg", b"from data");
    let public = t.path().join("public");
    write(&public, "icons/same.svg", b"from public!");
    write(&public, "fonts/f.woff2", b"font");
    write(&public, "scripts/foundry.mjs", b"code");

    let m = build_manifest(&data, Some(&public)).unwrap();
    let paths: Vec<&str> = m.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        ["fonts/f.woff2", "icons/same.svg", "modules/m/art/a.webp", "modules/m/sfx/Звук roll.OGG", "worlds/w/scenes/map.jpg"]
    );
    let same = m.entries.iter().find(|e| e.path == "icons/same.svg").unwrap();
    assert_eq!(same.size, 12, "при совпадении берётся файл из public");
    let a = m.entries.iter().find(|e| e.path == "modules/m/art/a.webp").unwrap();
    assert_eq!(a.size, 4);
    let real_ms = std::fs::metadata(d.join("modules/m/art/a.webp"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(a.mtime_ms.abs_diff(real_ms) <= 1);
    assert_eq!(m.version, 1);

    let written = write_manifest(&data, Some(&public)).unwrap();
    let file: AssetManifest = serde_json::from_slice(&std::fs::read(d.join(MANIFEST_FILE)).unwrap()).unwrap();
    assert_eq!(file.entries, written.entries);
    // Второй запуск перезаписывает файл, временных файлов не остаётся.
    write_manifest(&data, None).unwrap();
    let names: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
    assert!(build_manifest(&t.path().join("нет"), None).is_err());
}

/// Сравнение mtime с тем, что видит Node (ETag сервера Foundry строится по нему).
#[test]
fn mtime_matches_node() {
    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("u");
    for i in 0..20 {
        write(&data.join("Data"), &format!("f{i}.png"), b"x");
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let m = build_manifest(&data, None).unwrap();
    let script = "const fs=require('fs');const d=process.argv[1];for(const f of fs.readdirSync(d))console.log(f+' '+fs.statSync(d+'/'+f).mtime.getTime())";
    let out = std::process::Command::new("node").arg("-e").arg(script).arg(data.join("Data")).output().unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    let mut checked = 0;
    for line in out.lines() {
        let (name, ms) = line.split_once(' ').unwrap();
        let e = m.entries.iter().find(|e| e.path == name).unwrap();
        assert_eq!(e.mtime_ms, ms.parse::<u64>().unwrap(), "{name}");
        checked += 1;
    }
    assert_eq!(checked, 20);
}

/// Замер на реальной папке: FC_ASSET_BENCH_DATA=<папка с Data> [FC_ASSET_BENCH_PUBLIC=<public>]
#[test]
#[ignore]
fn bench_real_folder() {
    let data = std::env::var("FC_ASSET_BENCH_DATA").expect("нужна FC_ASSET_BENCH_DATA");
    let public = std::env::var("FC_ASSET_BENCH_PUBLIC").ok();
    let t0 = std::time::Instant::now();
    let m = write_manifest(Path::new(&data), public.as_deref().map(Path::new)).unwrap();
    let took = t0.elapsed();
    let size = std::fs::metadata(Path::new(&data).join("Data").join(MANIFEST_FILE)).unwrap().len();
    println!(
        "файлов: {}, объём: {:.1} МБ, время: {:.2} с, размер манифеста: {:.1} КБ",
        m.entries.len(),
        m.total_bytes() as f64 / 1048576.0,
        took.as_secs_f64(),
        size as f64 / 1024.0
    );
}

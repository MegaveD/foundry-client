//! Общее для тестов: фейковый сервер манифестов и сборка zip-архивов.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::Full;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;

/// Фейковый сервер: путь → содержимое. Можно менять на лету.
#[derive(Clone)]
pub struct FakeServer {
    pub base: String,
    routes: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl FakeServer {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let r = routes.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let r = r.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let body = r.lock().unwrap().get(req.uri().path()).cloned();
                        async move {
                            Ok::<_, hyper::Error>(match body {
                                Some(b) => Response::new(Full::new(Bytes::from(b))),
                                None => {
                                    let mut resp = Response::new(Full::new(Bytes::from_static(b"not found")));
                                    *resp.status_mut() = StatusCode::NOT_FOUND;
                                    resp
                                }
                            })
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
                });
            }
        });
        Self { base: format!("http://{addr}"), routes }
    }

    pub fn set(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.routes.lock().unwrap().insert(path.to_string(), body.into());
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// Опубликовать модуль: `/<id>/module.json` и `/<id>/<version>.zip`.
    /// Возвращает manifest-URL.
    pub fn publish(&self, id: &str, version: &str, nested: bool, extra: &[(&str, &[u8])]) -> String {
        let manifest = self.url(&format!("/{id}/module.json"));
        let download = self.url(&format!("/{id}/{version}.zip"));
        let json = module_json(id, version, Some(&manifest), Some(&download));
        let mut files: Vec<(String, Vec<u8>)> = vec![("module.json".into(), json.clone().into_bytes())];
        for (n, b) in extra {
            files.push((n.to_string(), b.to_vec()));
        }
        let prefix = if nested { format!("{id}-{version}/") } else { String::new() };
        let files: Vec<(String, Vec<u8>)> = files.into_iter().map(|(n, b)| (format!("{prefix}{n}"), b)).collect();
        self.set(&format!("/{id}/module.json"), json);
        self.set(&format!("/{id}/{version}.zip"), make_zip(&files));
        manifest
    }
}

pub fn module_json(id: &str, version: &str, manifest: Option<&str>, download: Option<&str>) -> String {
    let mut v = serde_json::json!({
        "id": id,
        "title": format!("Модуль {id}"),
        "version": version,
        "compatibility": { "minimum": 13, "verified": "13.351" },
    });
    if let Some(m) = manifest {
        v["manifest"] = m.into();
    }
    if let Some(d) = download {
        v["download"] = d.into();
    }
    serde_json::to_string_pretty(&v).unwrap()
}

/// Собрать zip из пар (имя, содержимое). Имена пишутся как есть (для zip-slip).
pub fn make_zip(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, body) in files {
        w.start_file(name.as_str(), opts).unwrap();
        w.write_all(body).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// Временная папка данных Foundry (Data/modules внутри).
pub fn temp_data() -> tempfile::TempDir {
    let d = tempfile::Builder::new().prefix("fc-master-test-").tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("Data").join("modules")).unwrap();
    std::fs::create_dir_all(d.path().join("Config")).unwrap();
    d
}

/// Есть ли в папке временные/резервные папки менеджера.
pub fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with(".fc-"))
                .collect()
        })
        .unwrap_or_default()
}

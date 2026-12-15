//! Live production HTTP/HTTPS server, TLS acceptor, background worker supervision, and healthcheck.
use crate::{db_init, offline_http, workers, write_gate};
use hyper::service::service_fn;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as HyperBuilder,
};
use openssl::ssl::{Ssl, SslAcceptor, SslFiletype, SslMethod};
use rusqlite::{Connection, OpenFlags};
use std::{
    error::Error,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_openssl::SslStream;
use tower::ServiceExt;

const HTTP_PORT: u16 = 8092;
const HTTPS_PORT: u16 = 443;

fn read_tls_acceptor(db_path: &Path) -> Option<SslAcceptor> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let enabled: String = conn
        .query_row("SELECT value FROM settings WHERE key='tls_enabled'", [], |r| r.get(0))
        .ok()?;
    if enabled != "1" {
        return None;
    }
    let tls_dir = db_path.parent().unwrap_or_else(|| Path::new(".")).join("tls");
    let cert = tls_dir.join("server.crt");
    let key = tls_dir.join("server.key");
    if !cert.is_file() || !key.is_file() {
        return None;
    }
    let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).ok()?;
    builder.set_certificate_chain_file(&cert).ok()?;
    builder.set_private_key_file(&key, SslFiletype::PEM).ok()?;
    builder.check_private_key().ok()?;
    Some(builder.build())
}

async fn serve_tls_listener(listener: TcpListener, acceptor: SslAcceptor, router: axum::Router) {
    loop {
        let Ok((stream, _addr)) = listener.accept().await else {
            break;
        };
        let acceptor = acceptor.clone();
        let router = router.clone();
        tokio::spawn(async move {
            let Ok(ssl) = Ssl::new(acceptor.context()) else {
                return;
            };
            let Ok(mut tls_stream) = SslStream::new(ssl, stream) else {
                return;
            };
            if Pin::new(&mut tls_stream).accept().await.is_err() {
                return;
            }
            let io = TokioIo::new(tls_stream);
            let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                let r = router.clone();
                async move { r.oneshot(req.map(axum::body::Body::new)).await }
            });
            let _ = HyperBuilder::new(TokioExecutor::new())
                .serve_connection(io, svc)
                .await;
        });
    }
}

pub async fn serve(db_path: &Path) -> Result<(), Box<dyn Error>> {
    let secret = std::env::var("TERMOKONTUR_SECRET")?;
    if secret.chars().count() < 32 || secret.starts_with("REPLACE_WITH_") {
        return Err("Set a unique TERMOKONTUR_SECRET (at least 32 characters)".into());
    }

    {
        let _guard = write_gate::startup(db_path)?;
        db_init::initialize(db_path)?;
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        db_init::bootstrap_admin(&conn)?;
        db_init::bootstrap_settings(&conn)?;
    }

    let canonical_db = db_path.canonicalize()?;
    let router = offline_http::build_live_router(canonical_db.clone(), &secret);

    let maint_task = tokio::spawn(workers::scheduled_maintenance(canonical_db.clone()));
    let mqtt_task = tokio::spawn(workers::sensor_mqtt_worker(canonical_db.clone()));
    let fw_task = if std::env::var("TERMOKONTUR_FETCH_FIRMWARE").as_deref() == Ok("1") {
        Some(tokio::spawn(workers::firmware_fetcher(canonical_db.clone())))
    } else {
        None
    };

    let host = std::env::var("TERMOKONTUR_HOST").unwrap_or_else(|_| "0.0.0.0".to_owned());
    let port: u16 = std::env::var("TERMOKONTUR_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(HTTP_PORT);

    if let Some(acceptor) = read_tls_acceptor(&canonical_db) {
        let http_listener = TcpListener::bind(format!("{host}:{port}")).await?;
        let mut tasks = vec![tokio::spawn(serve_tls_listener(
            http_listener,
            acceptor.clone(),
            router.clone(),
        ))];
        match TcpListener::bind(format!("{host}:{HTTPS_PORT}")).await {
            Ok(https_listener) => {
                eprintln!("Termokontur HTTPS server on {host}:{HTTPS_PORT} and {host}:{port}");
                tasks.push(tokio::spawn(serve_tls_listener(
                    https_listener,
                    acceptor,
                    router,
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("Port {HTTPS_PORT} requires CAP_NET_BIND_SERVICE; HTTPS still available on {port}");
            }
            Err(e) => return Err(e.into()),
        }
        let _ = tokio::signal::ctrl_c().await;
        for t in tasks {
            t.abort();
        }
    } else {
        let addr = format!("{host}:{port}");
        let listener = TcpListener::bind(&addr).await?;
        eprintln!("Termokontur live Rust server on http://{addr}");
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    }

    maint_task.abort();
    mqtt_task.abort();
    if let Some(t) = fw_task {
        t.abort();
    }
    Ok(())
}

pub async fn healthcheck() -> i32 {
    let port: u16 = std::env::var("TERMOKONTUR_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(HTTP_PORT);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .danger_accept_invalid_certs(true)
        .build()
    {
        Ok(c) => c,
        Err(_) => return 1,
    };
    for url in [
        format!("http://127.0.0.1:{port}/health"),
        format!("https://127.0.0.1:{HTTPS_PORT}/health"),
        format!("https://127.0.0.1:{port}/health"),
    ] {
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().as_u16() == 200 {
                return 0;
            }
        }
    }
    1
}

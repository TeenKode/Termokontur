//! Live production HTTP/HTTPS server, TLS acceptor, background worker supervision, and healthcheck.
use crate::{db_init, offline_http, workers, write_gate};
use hyper::service::service_fn;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as HyperBuilder,
};
use openssl::ssl::{Ssl, SslAcceptor};
use rusqlite::{Connection, OpenFlags};
use std::{
    error::Error,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_openssl::SslStream;
use tower::ServiceExt;

const HTTP_PORT: u16 = 8092;
const HTTPS_PORT: u16 = 443;

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn serve_tls_listener(
    listener: TcpListener,
    acceptor: SslAcceptor,
    router: axum::Router,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *stop_rx.borrow() {
            break;
        }
        let accepted = tokio::select! {
            res = listener.accept() => res,
            _ = stop_rx.changed() => break,
        };
        let Ok((stream, addr)) = accepted else {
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
            let svc = service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                req.extensions_mut().insert(axum::extract::ConnectInfo(addr));
                req.extensions_mut().insert(offline_http::IsHttps(true));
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
    let host = std::env::var("TERMOKONTUR_HOST").unwrap_or_else(|_| "0.0.0.0".to_owned());
    let port: u16 = std::env::var("TERMOKONTUR_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(HTTP_PORT);

    let mut previous_pair = None;
    loop {
        let pair = {
            let conn = Connection::open_with_flags(&canonical_db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            offline_http::tls_http::current_pair(&conn)
        };

        let disabling_tls = pair.0.is_empty() && pair.1.is_empty();
        let (acceptor, running_pair) = if !pair.0.is_empty() || !pair.1.is_empty() {
            let err = offline_http::tls_http::check_pair(&pair.0, &pair.1, &pair.2);
            if !err.is_empty() {
                eprintln!("HTTPS disabled; serving HTTP: {err}");
                (None, (String::new(), String::new(), String::new()))
            } else {
                match offline_http::tls_http::build_ssl_acceptor(&pair.0, &pair.1, &pair.2) {
                    Ok(acc) => (Some(acc), pair),
                    Err(err) => {
                        eprintln!("HTTPS disabled; serving HTTP: {err}");
                        (None, (String::new(), String::new(), String::new()))
                    }
                }
            }
        } else {
            (None, (String::new(), String::new(), String::new()))
        };

        if acceptor.is_some() || disabling_tls {
            if let Some(old) = previous_pair.take() {
                offline_http::tls_http::cleanup_replaced(&canonical_db, &old, &running_pair, None);
            }
            previous_pair = Some(running_pair.clone());
        }
        let (restart_tx, mut restart_rx) = tokio::sync::watch::channel(false);
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let tls_runtime = Arc::new(offline_http::TlsRuntime {
            running_pair,
            restart_tx,
        });

        let router = offline_http::build_live_router(
            canonical_db.clone(),
            &secret,
            Some(tls_runtime),
        );

        let maint_task = tokio::spawn(workers::scheduled_maintenance(canonical_db.clone()));
        let mqtt_task = tokio::spawn(workers::sensor_mqtt_worker(canonical_db.clone()));
        let fw_task = if std::env::var("TERMOKONTUR_FETCH_FIRMWARE").as_deref() == Ok("1") {
            Some(tokio::spawn(workers::firmware_fetcher(canonical_db.clone())))
        } else {
            None
        };

        let mut listener_tasks = Vec::new();
        if let Some(acceptor) = acceptor {
            let http_listener = TcpListener::bind(format!("{host}:{port}")).await?;
            listener_tasks.push(tokio::spawn(serve_tls_listener(
                http_listener,
                acceptor.clone(),
                router.clone(),
                stop_rx.clone(),
            )));
            if port != HTTPS_PORT {
                match TcpListener::bind(format!("{host}:{HTTPS_PORT}")).await {
                    Ok(https_listener) => {
                        eprintln!("Termokontur HTTPS server on {host}:{HTTPS_PORT} and {host}:{port}");
                        listener_tasks.push(tokio::spawn(serve_tls_listener(
                            https_listener,
                            acceptor,
                            router,
                            stop_rx.clone(),
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        eprintln!("Port {HTTPS_PORT} requires CAP_NET_BIND_SERVICE; HTTPS still available on {port}");
                    }
                    Err(e) => {
                        let _ = stop_tx.send(true);
                        for t in listener_tasks {
                            let _ = t.await;
                        }
                        maint_task.abort();
                        mqtt_task.abort();
                        if let Some(t) = fw_task {
                            t.abort();
                        }
                        return Err(e.into());
                    }
                }
            } else {
                eprintln!("Termokontur HTTPS server on {host}:{port}");
            }
        } else {
            let addr = format!("{host}:{port}");
            let listener = TcpListener::bind(&addr).await?;
            eprintln!("Termokontur live Rust server on http://{addr}");
            let mut http_stop = stop_rx.clone();
            listener_tasks.push(tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    if !*http_stop.borrow() {
                        let _ = http_stop.changed().await;
                    }
                })
                .await;
            }));
        }

        let should_shutdown = tokio::select! {
            () = shutdown_signal() => true,
            res = restart_rx.changed() => res.is_err(),
        };

        let _ = stop_tx.send(true);
        for mut task in listener_tasks {
            if tokio::time::timeout(Duration::from_secs(3), &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }

        maint_task.abort();
        let _ = maint_task.await;
        mqtt_task.abort();
        let _ = mqtt_task.await;
        if let Some(t) = fw_task {
            t.abort();
            let _ = t.await;
        }

        if should_shutdown {
            return Ok(());
        }
    }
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

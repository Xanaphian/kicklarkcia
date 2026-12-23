use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use kicklarkcia_core::{ApiKeySource, CoreConfig, CoreService};
use kicklarkcia_web::api::{build_startup_warnings, check_tools};
use kicklarkcia_web::remote::build_public_router;
use kicklarkcia_web::{build_router, AppState, DEFAULT_PORT};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let port = match read_port() {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("Hata: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let data_dir = read_data_dir();
    let config = CoreConfig::new(data_dir.clone());
    let tools_cfg = config.tools.clone();
    let api_key_source = ApiKeySource::Env;

    let core = match CoreService::new(config) {
        Ok(service) => Arc::new(service),
        Err(err) => {
            eprintln!("Hata: Çekirdek servisi başlatılamadı: {err}");
            return ExitCode::FAILURE;
        }
    };

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) if err.kind() == ErrorKind::AddrInUse => {
            eprintln!(
                "Hata: 127.0.0.1:{port} portu zaten kullanımda. Farklı bir port seçmek için KICKLARKCIA_PORT ortam değişkenini ayarlayın."
            );
            return ExitCode::FAILURE;
        }
        Err(err) => {
            eprintln!("Hata: 127.0.0.1:{port} adresi dinlenemedi: {err}");
            return ExitCode::FAILURE;
        }
    };

    let bound_port = match listener.local_addr() {
        Ok(local) => local.port(),
        Err(err) => {
            eprintln!("Hata: Dinlenen port okunamadı: {err}");
            return ExitCode::FAILURE;
        }
    };

    let tools_status = check_tools(&tools_cfg).await;
    let has_key = api_key_source.resolve().is_ok();
    let backend = core
        .get_settings()
        .map(|s| s.analysis_backend)
        .unwrap_or_default();
    let warnings = build_startup_warnings(backend, has_key, &tools_status);

    println!("kicklarkcia arayüzü hazır: http://127.0.0.1:{bound_port}");
    println!("Veri klasörü: {}", data_dir.display());
    for warning in &warnings {
        warn!("{warning}");
        eprintln!("Uyarı: {warning}");
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let state = AppState::with_shutdown(
        core.clone(),
        bound_port,
        api_key_source,
        tools_status,
        shutdown_tx.clone(),
    );
    let public_server = start_public_server(&state).await;
    let router = build_router(state);

    let worker_core = core.clone();
    let worker_rx = shutdown_rx.clone();
    let worker_handle = tokio::spawn(async move {
        worker_core.run_worker_loop(worker_rx).await;
    });

    let scanner_core = core.clone();
    let scanner_rx = shutdown_rx.clone();
    let scanner_handle = tokio::spawn(async move {
        scanner_core.run_scanner_loop(scanner_rx).await;
    });

    let server_shutdown_tx = shutdown_tx.clone();
    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            wait_for_ctrl_c().await;
            println!("\nKapatılıyor, arka plan görevleri durduruluyor...");
            let _ = server_shutdown_tx.send(true);
        })
        .await;

    let _ = shutdown_tx.send(true);
    if let Some(handle) = public_server {
        let _ = handle.await;
    }
    let _ = worker_handle.await;
    let _ = scanner_handle.await;

    if let Err(err) = serve_result {
        error!(error = %err, "HTTP sunucusu hatayla sonlandı");
        eprintln!("Hata: Sunucu çalışırken beklenmeyen hata oluştu: {err}");
        return ExitCode::FAILURE;
    }

    info!("kicklarkcia temiz biçimde kapatıldı");
    ExitCode::SUCCESS
}

/// Opens the listener for the tunnel if `uzak-erisim.json` is there. The local site works anyway.
async fn start_public_server(state: &AppState) -> Option<JoinHandle<()>> {
    if let Some(err) = state.remote.config_error() {
        eprintln!("Uyarı: {err}");
    }
    let config = state.remote.config()?.clone();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.port);
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("Uyarı: Uzak erişim açılamadı ({addr}): {err}");
            return None;
        }
    };
    println!("Uzak erişim (şifreli): {}", config.public_url());
    let mut shutdown = state.shutdown_tx.subscribe();
    let router = build_public_router(state.clone(), config);
    Some(tokio::spawn(async move {
        let stop = async move {
            let _ = shutdown.wait_for(|stop| *stop).await;
        };
        if let Err(err) = axum::serve(listener, router)
            .with_graceful_shutdown(stop)
            .await
        {
            error!(error = %err, "Uzak erişim sunucusu hatayla sonlandı");
        }
    }))
}

fn read_port() -> Result<u16, String> {
    match std::env::var("KICKLARKCIA_PORT") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(DEFAULT_PORT);
            }
            let parsed = trimmed.parse::<u16>().map_err(|_| {
                format!(
                    "Geçersiz KICKLARKCIA_PORT değeri: '{trimmed}'. 1 ile 65535 arasında bir sayı olmalıdır."
                )
            })?;
            if parsed == 0 {
                return Err(
                    "KICKLARKCIA_PORT 0 olamaz. 1 ile 65535 arasında bir port belirtin."
                        .to_string(),
                );
            }
            Ok(parsed)
        }
        Err(_) => Ok(DEFAULT_PORT),
    }
}

fn read_data_dir() -> PathBuf {
    match std::env::var("KICKLARKCIA_DATA") {
        Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw.trim()),
        _ => PathBuf::from("data"),
    }
}

async fn wait_for_ctrl_c() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        error!(error = %err, "Ctrl+C sinyali dinlenemedi");
    }
}

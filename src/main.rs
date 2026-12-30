use routerx_rs::{catalog::Catalog, config::Config, server, state::AppState, store::Store};

#[tokio::main]
async fn main() {
    let base_catalog = Catalog::load(&[]);
    let pre_config = Config::from_env(&base_catalog);
    let mut catalog = Catalog::load(&pre_config.extra_providers);
    let mut config = Config::from_env(&catalog);

    if let Ok(path) = std::env::var("ROUTERX_BACKUP_FILE") {
        let path = path.trim();
        if !path.is_empty() {
            match routerx_rs::config::load_backup(path, &catalog) {
                Ok(backup) => {
                    let conns = backup.connection_count;
                    let combos = backup.combos.len();
                    let models = backup.model_count;
                    catalog.import_models(&backup.models);
                    config.apply_backup(backup);
                    println!(
                        "backup imported from {path}: connections={conns} combos={combos} models={models}"
                    );
                }
                Err(e) => eprintln!("warning: backup import failed: {e}"),
            }
        }
    }

    let mut store = Store::load(config.clone());
    if let Ok(path) = std::env::var("ROUTERX_BACKUP_FILE") {
        let path = path.trim();
        if !path.is_empty() {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) {
                    let result = store.import_backup(&root, &catalog);
                    if let Err(e) = store.save() {
                        eprintln!("warning: failed to persist imported backup: {e}");
                    }
                    println!("backup details imported into store: {result}");
                }
            }
        }
    }
    let (runtime_config, runtime_catalog) = store.build_runtime();
    let host = runtime_config.host.clone();
    let port = runtime_config.port;
    let state = AppState::new_with_store(runtime_config, runtime_catalog, store);

    println!(
        "9routerx-rs {} listening on http://{}:{} (providers={}, free_models={}, keyless_models={}, combos={}, auth={})",
        env!("CARGO_PKG_VERSION"),
        host,
        port,
        state.cat().providers.len(),
        state.cat().free_count(),
        state.cat().keyless_model_count(),
        state.cfg().combos.len(),
        if state.cfg().api_keys.is_empty() { "open" } else { "required" }
    );

    routerx_rs::oauth_ext::spawn_refresh_loop(state.clone());

    let app = server::router(state).fallback(server::fallback);
    let addr = format!("{host}:{port}");
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
    {
        eprintln!("server error: {e}");
        std::process::exit(1);
    }
}

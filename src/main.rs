mod cli;
mod config;
mod delivery;
mod snapshot;
mod store;
mod tools;

use amused_sdk::Connection;
use anyhow::{Context, Result, bail, ensure};
use config::Config;
use delivery::Fuse;
use snapshot::{Listing, View};
use std::{
    env,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use store::Store;
use tokio::{
    sync::Notify,
    time::{self, MissedTickBehavior},
};

struct App {
    cfg: Config,
    state: Mutex<Store>,
    routing: tokio::sync::Mutex<()>,
    wake: Notify,
}
impl App {
    fn new(store: Store) -> Self {
        Self {
            cfg: store.cfg.clone(),
            state: Mutex::new(store),
            routing: tokio::sync::Mutex::new(()),
            wake: Notify::new(),
        }
    }
    fn store(&self) -> MutexGuard<'_, Store> {
        self.state.lock().expect("store lock")
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_millis() as i64
}

async fn sample(app: &App, listing: &mut Listing, refresh: bool) -> Result<()> {
    let ps = match cli::read(cli::PS).await {
        Ok(value) => value,
        Err("unreachable") => return app.store().down(now()),
        Err(code) => {
            // A malformed page alone does not establish a runtime outage.
            let down = match cli::read(&["status"]).await {
                Ok(v) => v["runtime"]["reachable"]
                    .as_bool()
                    .map_or_else(|| v["app"]["running"] == false, |reachable| !reachable),
                Err(e) => e == "unreachable",
            };
            if down {
                return app.store().down(now());
            }
            app.store().health = code;
            eprintln!("ps unavailable: {code}");
            return Ok(());
        }
    };
    let read = async {
        if refresh {
            *listing = Listing::parse(&cli::read(cli::LIST).await?)?;
        }
        let view = View::parse(&ps, listing)?;
        let inventory = if app.store().needs_inventory(&view) {
            Some(snapshot::inventory(
                &view.installation,
                &cli::read(cli::INVENTORY).await?,
            )?)
        } else {
            None
        };
        Ok::<_, &'static str>((view, inventory))
    }
    .await;
    match read {
        Ok((view, inventory)) => app.store().observe(view, inventory.as_ref(), now()),
        Err(code) => {
            eprintln!("snapshot rejected: {code}");
            app.store().health = "incomplete_snapshot";
            Ok(())
        }
    }
}

async fn sampler(app: &App, shadow: bool) -> Result<()> {
    let mut tick = time::interval(Duration::from_secs(app.cfg.poll_seconds));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut listing = Listing::default();
    let mut index = 0u64;
    loop {
        tick.tick().await;
        sample(app, &mut listing, index.is_multiple_of(4)).await?;
        index += 1;
        if shadow {
            let mut s = app.store();
            let trees = s.data.view.as_ref().map_or(0, |v| v.trees.len());
            eprintln!(
                "shadow source={} trees={} open={} events={}",
                s.health,
                trees,
                s.data.episodes.len(),
                s.pending.len()
            );
            s.pending.clear();
            s.retire()?;
        } else {
            app.wake.notify_one();
        }
    }
}

async fn broker(app: Arc<App>, socket: &Path) -> Result<()> {
    let mut fuse = Fuse::default();
    loop {
        match Connection::connect_provider(socket, tools::Service(app.clone())).await {
            Ok(conn) => {
                let client = conn.client();
                ensure!(
                    client.hello().namespaces.contains("orca"),
                    "missing orca namespace"
                );
                for op in ["chat.send_text", "chat.lookup"] {
                    ensure!(
                        client.granted_operations().contains(op),
                        "missing {op} grant"
                    );
                }
                eprintln!("connected to AMuseD");
                let closed = conn.wait_closed();
                tokio::pin!(closed);
                loop {
                    fuse.flush(&app, &client, now()).await?;
                    tokio::select! {
                        result=&mut closed=>{
                            eprintln!("broker disconnected (clean={})",result.is_ok());
                            break;
                        }
                        _=app.wake.notified()=>{},
                        _=time::sleep(Duration::from_secs(5))=>{},
                    }
                }
            }
            Err(_) => eprintln!("AMuseD unavailable, retrying"),
        }
        time::sleep(Duration::from_secs(3)).await;
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (path, mode, code) = match args.as_slice() {
        [arg] if arg == "--help" => {
            println!("usage: amused-orca [--shadow | --alerts | --ack CODE] CONFIG.toml");
            println!(
                "Set STATE_DIRECTORY to a private directory. Only a bare config path connects to AMuseD."
            );
            return Ok(());
        }
        [p] if !p.starts_with('-') => (p, "live", None),
        [m, p] if matches!(m.as_str(), "--shadow" | "--alerts") => (p, m.as_str(), None),
        [m, c, p] if m == "--ack" => (p, m.as_str(), Some(c.as_str())),
        _ => bail!("usage: amused-orca [--shadow | --alerts | --ack CODE] CONFIG.toml"),
    };
    let dir = PathBuf::from(env::var_os("STATE_DIRECTORY").context("set STATE_DIRECTORY")?);
    let cfg = Config::load(Path::new(path))?;
    let mut store =
        Store::open(&dir, cfg, mode == "--shadow").context("open or lock provider state")?;
    if mode == "--alerts" {
        println!("{}", store.data.alerts(None, &store.cfg));
        return Ok(());
    }
    if let Some(code) = code {
        ensure!(
            store.acknowledge(Some(code), None)? == 1,
            "unknown or already acknowledged code"
        );
        return Ok(());
    }
    let app = Arc::new(App::new(store));
    if mode == "--shadow" {
        return sampler(&app, true).await;
    }
    let socket = env::var_os("AMUSED_SOCKET").unwrap_or_else(|| "/run/amused/control.sock".into());
    tokio::select! {
        result=sampler(&app,false)=>result,
        result=broker(app.clone(),Path::new(&socket))=>result,
    }
}

#[cfg(test)]
mod tests;

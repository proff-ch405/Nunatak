//! `nunatak`: the command line for a running Nunatak. See
//! docs/architecture.md, §9.
//!
//! It talks to the same HTTP API as the web UI, so it works inside the
//! container and from another machine. `nunatak login` asks for the admin
//! password and keeps the session in `~/.config/nunatak/session.json`
//! (readable only by you) for 30 days.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const DEFAULT_URL: &str = "http://127.0.0.1:8080";
const URL_ENV: &str = "NUNATAK_URL";
const PASSWORD_ENV: &str = "NUNATAK_PASSWORD";

#[derive(Parser)]
#[command(name = "nunatak", version, about = "Command line for a Nunatak server")]
struct Cli {
    /// The server, such as http://nas:8080. Default: the URL you logged in
    /// to, then $NUNATAK_URL, then http://127.0.0.1:8080.
    #[arg(long, global = true)]
    url: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Log in with the admin password ($NUNATAK_PASSWORD, or asked for).
    Login,
    /// End the session.
    Logout,
    /// Storage, the torrent engine and the VPN.
    Status,
    /// What a repository, Hugging Face link, magnet link or hash matches.
    Find { query: String },
    /// Download something: the best-seeded listing that matches, or the
    /// repository from Hugging Face when no provider lists it.
    Add {
        query: String,
        /// Fetch from Hugging Face even if a provider lists it.
        #[arg(long)]
        hf: bool,
        /// Keep it whatever the planner decides.
        #[arg(long)]
        pin: bool,
        /// Follow the repository and download new revisions.
        #[arg(long)]
        follow: bool,
        /// Only these files, folders (ending in /) or patterns such as
        /// '*Q4_K_M*'. Repeat for more. Also applies to followed revisions.
        #[arg(long = "file", value_name = "PATTERN")]
        files: Vec<String>,
    },
    /// Add what no provider lists: a .torrent file, or files already on a
    /// volume (made into a torrent and seeded where they are, by hardlink).
    /// For a magnet link or info hash, use `add`.
    Import {
        /// A .torrent file to download.
        #[arg(long, conflicts_with = "volume")]
        torrent: Option<std::path::PathBuf>,
        /// The volume holding PATH.
        #[arg(long, requires = "path")]
        volume: Option<String>,
        /// A folder or file inside the volume, relative to its root.
        path: Option<String>,
        /// List it as a dataset rather than a model.
        #[arg(long)]
        dataset: bool,
        /// Only these files of a .torrent. Repeat for more.
        #[arg(long = "file", value_name = "PATTERN")]
        files: Vec<String>,
    },
    /// Torrents held here.
    Torrents,
    /// Jobs, newest first.
    Jobs {
        /// Refresh every two seconds until interrupted.
        #[arg(long)]
        watch: bool,
    },
    /// Cancel a job.
    Cancel { job: i64 },
    /// Queue a failed or cancelled job again.
    Retry { job: i64 },
    /// The planner's current plan.
    Plan {
        /// Plan now. It acts only if the planner's mode is "on".
        #[arg(long)]
        now: bool,
    },
    /// Move a held torrent to another volume (default: the archive volume
    /// with the most room).
    Migrate {
        torrent: i64,
        /// The volume to move it to.
        #[arg(long)]
        to: Option<String>,
    },
    /// Check a held torrent's files against their SHA-256 now.
    Verify {
        /// The torrent; leave out with --all.
        torrent: Option<i64>,
        /// Check every seeding torrent.
        #[arg(long, conflicts_with = "torrent")]
        all: bool,
    },
    /// The torrent engine.
    #[command(subcommand)]
    Engine(EngineCommand),
    /// Make a download link for a held torrent.
    Link {
        torrent: i64,
        /// Only this folder inside it.
        #[arg(long)]
        path: Option<String>,
        /// Hours until it expires (default a week).
        #[arg(long)]
        hours: Option<u64>,
    },
}

#[derive(Subcommand)]
enum EngineCommand {
    /// Remove every seeding torrent from the engine and add it back from
    /// Nunatak's records, for example after the engine lost its state.
    Rebuild {
        /// Then have the engine read every piece from disk again.
        #[arg(long)]
        recheck: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct Saved {
    url: String,
    token: String,
    csrf_token: String,
}

fn session_file() -> Option<PathBuf> {
    let set = |k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = set("XDG_CONFIG_HOME")
        .or_else(|| set("HOME").map(|h| h.join(".config")))
        .filter(|p| p.is_absolute())?;
    Some(base.join("nunatak").join("session.json"))
}

fn load_saved() -> Option<Saved> {
    let text = std::fs::read_to_string(session_file()?).ok()?;
    serde_json::from_str(&text).ok()
}

fn save(saved: &Saved) -> Result<(), String> {
    let path = session_file().ok_or("cannot find a home folder for the session file")?;
    let dir = path.parent().expect("has a parent");
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let text = serde_json::to_string(saved).expect("serializes");
    write_private(&path, text.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}

struct Api {
    http: reqwest::Client,
    url: String,
    saved: Option<Saved>,
}

impl Api {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, String> {
        let mut req = self
            .http
            .request(method.clone(), format!("{}/api/v1{path}", self.url));
        if let Some(s) = &self.saved {
            req = req.header("cookie", format!("nunatak_session={}", s.token));
            if method != Method::GET {
                req = req.header("x-csrf-token", &s.csrf_token);
            }
        }
        if let Some(b) = body {
            req = req
                .header("content-type", "application/json")
                .body(b.to_string());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("cannot reach {}: {e}", self.url))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == StatusCode::UNAUTHORIZED {
            return Err("not logged in, or the session ended: run `nunatak login`".into());
        }
        if !status.is_success() {
            let msg = value["error"].as_str().unwrap_or(&text).to_owned();
            return Err(format!("{status}: {msg}"));
        }
        Ok(value)
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.call(Method::GET, path, None).await
    }
}

fn bytes(n: &Value) -> String {
    let Some(n) = n.as_f64() else {
        return "unknown".into();
    };
    let units = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = n;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{v} B")
    } else {
        format!("{v:.1} {}", units[i])
    }
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn encode(q: &str) -> String {
    q.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn login(api: &Api) -> Result<(), String> {
    let password = match std::env::var(PASSWORD_ENV) {
        Ok(p) if !p.is_empty() => p,
        _ => rpassword::prompt_password("Admin password: ")
            .map_err(|e| format!("cannot read the password: {e}"))?,
    };
    let resp = api
        .http
        .post(format!("{}/api/v1/auth/login", api.url))
        .header("content-type", "application/json")
        .body(json!({ "password": password }).to_string())
        .send()
        .await
        .map_err(|e| format!("cannot reach {}: {e}", api.url))?;
    let status = resp.status();
    let cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix("nunatak_session="))
        .map(|c| c.split(';').next().unwrap_or("").to_owned());
    let value: Value =
        serde_json::from_str(&resp.text().await.unwrap_or_default()).unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!(
            "{status}: {}",
            value["error"].as_str().unwrap_or("login failed")
        ));
    }
    let (Some(token), Some(csrf)) = (cookie, value["csrf_token"].as_str()) else {
        return Err("the server did not start a session".into());
    };
    save(&Saved {
        url: api.url.clone(),
        token,
        csrf_token: csrf.to_owned(),
    })?;
    println!("Logged in to {}.", api.url);
    Ok(())
}

async fn status(api: &Api) -> Result<(), String> {
    let storage = api.get("/storage").await?;
    println!("Volumes");
    for v in storage["volumes"].as_array().into_iter().flatten() {
        println!(
            "  {:<12} {:>10} used, {:>10} reserved, {:>10} free of {}  ({})",
            text(&v["name"]),
            bytes(&v["used_bytes"]),
            bytes(&v["reserved_bytes"]),
            bytes(&v["available_bytes"]),
            bytes(&v["budget_bytes"]),
            v["roles"]
                .as_array()
                .map(|r| r.iter().map(text).collect::<Vec<_>>().join(", "))
                .unwrap_or_default(),
        );
    }
    let engine = api.get("/engine").await?;
    println!(
        "Engine   {} (libtorrent {}, {} restarts)",
        text(&engine["state"]),
        text(&engine["libtorrent"]),
        text(&engine["restarts"])
    );
    let vpn = api.get("/vpn").await?;
    if vpn["configured"] == true {
        println!(
            "VPN      {}, forwarded port {}{}",
            text(&vpn["vpn"]),
            text(&vpn["forwarded_port"]),
            if vpn["held"] == true {
                "; transfers paused"
            } else {
                ""
            }
        );
    } else {
        println!("VPN      not configured");
    }
    Ok(())
}

fn print_rows(items: &[Value]) {
    for r in items {
        println!(
            "  {:<10} {:<48} {:>4} seeders {:>10}{}",
            text(&r["provider"]),
            format!(
                "{}{}",
                text(&r["repo_id"]),
                r["subset"]
                    .as_str()
                    .map(|s| format!(" ({s})"))
                    .unwrap_or_default()
            ),
            text(&r["seeders"]),
            bytes(&r["size_bytes"]),
            if r["held"] == true { "  held" } else { "" }
        );
    }
}

async fn add(
    api: &Api,
    query: &str,
    hf: bool,
    pin: bool,
    follow: bool,
    files: &[String],
) -> Result<(), String> {
    let found = api.get(&format!("/find?q={}", encode(query))).await?;
    let lookup = &found["lookup"];
    let items = found["items"].as_array().cloned().unwrap_or_default();
    let best = items
        .iter()
        .filter(|r| r["held"] != true && r["ready"] != false)
        .max_by_key(|r| r["seeders"].as_i64().unwrap_or(-1));
    let mut snapshot = None;
    if let (false, Some(r)) = (hf, best) {
        let job = api
            .call(
                Method::POST,
                "/acquire",
                Some(json!({
                    "provider": r["provider"],
                    "external_id": r["external_id"],
                    "files": files,
                })),
            )
            .await?;
        println!(
            "Queued {} from {} as job {}.",
            text(&r["repo_id"]),
            text(&r["provider"]),
            text(&job["id"])
        );
        snapshot = r["snapshot_id"].as_i64();
    } else if lookup["kind"] == "repository" && !files.is_empty() {
        return Err(
            "choosing files works for listings a provider serves; Hugging Face adds fetch every file"
                .into(),
        );
    } else if lookup["kind"] == "repository" {
        let job = api
            .call(
                Method::POST,
                "/snapshots",
                Some(json!({
                    "repo_type": lookup["repo_type"].as_str().unwrap_or("model"),
                    "repo_id": lookup["repo_id"],
                    "revision": lookup["revision"],
                })),
            )
            .await?;
        println!(
            "Queued {} from Hugging Face as job {}.",
            text(&lookup["repo_id"]),
            text(&job["id"])
        );
    } else if items.iter().any(|r| r["held"] == true) {
        println!("Already held.");
        snapshot = items.iter().find_map(|r| r["snapshot_id"].as_i64());
    } else if lookup["kind"] == "torrent" {
        // A magnet or info hash no catalog lists: look its files up first.
        let job = api
            .call(
                Method::POST,
                "/imports",
                Some(json!({"magnet": query, "files": files})),
            )
            .await?;
        println!(
            "No catalog lists it. Fetching its file list, then downloading it, as job {}.",
            text(&job["id"])
        );
    } else {
        return Err(found["note"]
            .as_str()
            .unwrap_or("nothing in the catalog matches")
            .to_owned());
    }
    if pin {
        match snapshot {
            Some(id) => {
                api.call(Method::PUT, &format!("/snapshots/{id}/pin"), None)
                    .await?;
                println!("Pinned.");
            }
            None => println!("Not pinned yet: pin it once the download has started."),
        }
    }
    if follow {
        let (repo_type, repo_id) = match best.or(items.first()) {
            Some(r) => (r["repo_type"].clone(), r["repo_id"].clone()),
            None => (
                json!(lookup["repo_type"].as_str().unwrap_or("model")),
                lookup["repo_id"].clone(),
            ),
        };
        api.call(
            Method::PUT,
            "/follows",
            Some(json!({
                "repo_type": repo_type,
                "repo_id": repo_id,
                "auto_fetch": true,
                "file_filter": files,
            })),
        )
        .await?;
        println!("Following {}.", text(&repo_id));
    }
    Ok(())
}

fn job_line(j: &Value) -> String {
    let p = &j["progress"];
    let done = p["bytes_done"].as_f64();
    let total = p["bytes_total"].as_f64().filter(|t| *t > 0.0);
    let pct = match (done, total) {
        (Some(d), Some(t)) => format!("{:>5.1}%", d * 100.0 / t),
        _ => "      ".into(),
    };
    format!(
        "  {:>5}  {:<8} {:<10} {:<10} {pct}  {}",
        text(&j["id"]),
        text(&j["kind"]),
        text(&j["state"]),
        p["stage"].as_str().unwrap_or(""),
        j["error"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| j["target"]["external_id"].as_str().map(str::to_owned))
            .or_else(|| j["target"]["repo_id"].as_str().map(str::to_owned))
            .unwrap_or_default()
    )
}

async fn jobs(api: &Api, watch: bool) -> Result<(), String> {
    loop {
        let list = api.get("/jobs").await?;
        if watch {
            print!("\x1b[2J\x1b[H");
        }
        println!("     id  kind     state      stage      done");
        for j in list.as_array().into_iter().flatten().take(40) {
            println!("{}", job_line(j));
        }
        if !watch {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    let saved = load_saved();
    let url = cli
        .url
        .clone()
        .or_else(|| saved.as_ref().map(|s| s.url.clone()))
        .or_else(|| std::env::var(URL_ENV).ok())
        .unwrap_or_else(|| DEFAULT_URL.to_owned())
        .trim_end_matches('/')
        .to_owned();
    // A saved session only counts for the server it came from.
    let saved = saved.filter(|s| s.url == url);
    let api = Api {
        http: reqwest::Client::builder()
            .user_agent(concat!("nunatak/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?,
        url,
        saved,
    };
    match cli.command {
        Command::Login => login(&api).await,
        Command::Logout => {
            if api.saved.is_some() {
                let _ = api.call(Method::POST, "/auth/logout", None).await;
            }
            if let Some(p) = session_file() {
                let _ = std::fs::remove_file(p);
            }
            println!("Logged out.");
            Ok(())
        }
        Command::Status => status(&api).await,
        Command::Find { query } => {
            let found = api.get(&format!("/find?q={}", encode(&query))).await?;
            let items = found["items"].as_array().cloned().unwrap_or_default();
            print_rows(&items);
            if let Some(note) = found["note"].as_str() {
                println!("{note}");
            }
            Ok(())
        }
        Command::Add {
            query,
            hf,
            pin,
            follow,
            files,
        } => add(&api, &query, hf, pin, follow, &files).await,
        Command::Import {
            torrent,
            volume,
            path,
            dataset,
            files,
        } => {
            use base64::Engine as _;
            let repo_type = if dataset { "dataset" } else { "model" };
            let body = match (torrent, volume, path) {
                (Some(file), None, None) => {
                    let bytes = std::fs::read(&file)
                        .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
                    json!({
                        "torrent": base64::engine::general_purpose::STANDARD.encode(bytes),
                        "repo_type": repo_type,
                        "files": files,
                    })
                }
                (None, Some(volume), Some(path)) => {
                    json!({"volume": volume, "path": path, "repo_type": repo_type})
                }
                _ => return Err("give --torrent FILE, or --volume NAME PATH".into()),
            };
            let job = api.call(Method::POST, "/imports", Some(body)).await?;
            println!(
                "Queued as job {} ({}).",
                text(&job["id"]),
                text(&job["kind"])
            );
            Ok(())
        }
        Command::Migrate { torrent, to } => {
            let job = api
                .call(
                    Method::POST,
                    "/migrations",
                    Some(json!({"torrent_id": torrent, "to": to})),
                )
                .await?;
            println!(
                "Queued the move of torrent {torrent} as job {}.",
                text(&job["id"])
            );
            Ok(())
        }
        Command::Verify { torrent, all } => {
            let body = match (torrent, all) {
                (Some(t), _) => json!({"torrent_id": t}),
                (None, true) => json!({"all": true}),
                (None, false) => return Err("name a torrent, or give --all".into()),
            };
            let reply = api.call(Method::POST, "/verify", Some(body)).await?;
            match reply["queued"].as_i64() {
                Some(n) => {
                    println!("Queued a check of {n} torrents. Follow them with: nunatak jobs")
                }
                None => println!("Queued the check as job {}.", text(&reply["id"])),
            }
            Ok(())
        }
        Command::Engine(EngineCommand::Rebuild { recheck }) => {
            let r = api
                .call(
                    Method::POST,
                    "/engine/rebuild",
                    Some(json!({"recheck": recheck})),
                )
                .await?;
            println!(
                "Added back {} torrents; {} rechecking from disk.",
                text(&r["torrents"]),
                text(&r["rechecked"])
            );
            Ok(())
        }
        Command::Torrents => {
            let list = api.get("/torrents").await?;
            for t in list.as_array().into_iter().flatten() {
                println!(
                    "  {:>5}  {:<48} {:<10} {:<10} {}",
                    text(&t["torrent_id"]),
                    text(&t["repo_id"]),
                    text(&t["volume"]),
                    text(&t["state"]),
                    t["engine"]["paused"]
                        .as_bool()
                        .map(|p| if p { "paused" } else { "" })
                        .unwrap_or("")
                );
            }
            Ok(())
        }
        Command::Jobs { watch } => jobs(&api, watch).await,
        Command::Cancel { job } => {
            api.call(Method::POST, &format!("/jobs/{job}/cancel"), None)
                .await?;
            println!("Cancelled job {job}.");
            Ok(())
        }
        Command::Retry { job } => {
            api.call(Method::POST, &format!("/jobs/{job}/retry"), None)
                .await?;
            println!("Queued job {job} again.");
            Ok(())
        }
        Command::Plan { now } => {
            let plan = if now {
                api.call(Method::POST, "/plan", None).await?
            } else {
                api.get("/plan").await?
            };
            println!(
                "Mode {}, strategy {}",
                text(&plan["mode"]),
                text(&plan["strategy"])
            );
            for a in plan["actions"].as_array().into_iter().flatten() {
                println!(
                    "  {:<10} {:<48} {}",
                    text(&a["kind"]),
                    text(&a["repo_id"]),
                    text(&a["reason"])
                );
            }
            Ok(())
        }
        Command::Link {
            torrent,
            path,
            hours,
        } => {
            let made = api
                .call(
                    Method::POST,
                    "/downloads/tokens",
                    Some(json!({"torrent_id": torrent, "prefix": path, "expires_hours": hours})),
                )
                .await?;
            println!(
                "{} files, {}, until {}. Shown only once.",
                text(&made["files"]),
                bytes(&made["bytes"]),
                text(&made["expires_at"])
            );
            println!("  aria2c -i {}{}", api.url, text(&made["manifest"]));
            if let Some(zip) = made["zip"].as_str() {
                println!("  ZIP: {}{zip}", api.url);
            }
            Ok(())
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run(Cli::parse()).await {
        eprintln!("nunatak: {e}");
        std::process::exit(1);
    }
}

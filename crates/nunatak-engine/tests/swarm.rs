//! Runs real engine processes on 127.0.0.1: one seeds a hybrid torrent, the
//! other downloads it. No network beyond loopback is used: DHT, local peer
//! discovery, UPnP and NAT-PMP are off and peers are connected directly.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nunatak_engine::ffi::bridge;
use nunatak_engine_proto::client::EngineProcess;
use nunatak_engine_proto::{
    AddTorrent, Command, Event, Response, Settings, Source, TorrentState, TorrentStatus,
};

const WAIT: Duration = Duration::from_secs(60);

fn settings() -> Settings {
    Settings {
        listen_interfaces: "127.0.0.1:0".into(),
        dht: false,
        lsd: false,
        upnp: false,
        natpmp: false,
        ..Settings::default()
    }
}

/// Deterministic bytes that do not compress or repeat within a piece.
fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    a: Vec<u8>,
    b: Vec<u8>,
    metainfo: Vec<u8>,
}

/// A folder `set` with two files, and a hybrid torrent of it.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let set = root.join("seed").join("set");
    std::fs::create_dir_all(&set).unwrap();
    let a = noise(300 * 1024 + 17, 1);
    let b = noise(200 * 1024 + 5, 2);
    std::fs::write(set.join("a.bin"), &a).unwrap();
    std::fs::write(set.join("b.bin"), &b).unwrap();
    let metainfo = bridge::create_torrent(set.to_str().unwrap(), 16 * 1024, &[]).unwrap();
    Fixture {
        _dir: dir,
        root,
        a,
        b,
        metainfo,
    }
}

async fn start(state: &Path) -> (EngineProcess, u16) {
    let exe = Path::new(env!("CARGO_BIN_EXE_nunatak-engine"));
    let engine = EngineProcess::spawn(exe, &[OsStr::new("--state-dir"), state.as_os_str()])
        .await
        .unwrap();
    let mut events = engine.subscribe();
    assert_eq!(
        engine
            .request(Command::Configure(settings()))
            .await
            .unwrap(),
        Response::Done
    );
    let port = tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Listening { port, .. } = events.recv().await.unwrap() {
                return port;
            }
        }
    })
    .await
    .expect("engine did not start listening");
    (engine, port)
}

async fn add(engine: &EngineProcess, source: Source, save_path: &Path, prio: Vec<u8>) -> String {
    match engine
        .request(Command::Add(AddTorrent {
            source,
            save_path: save_path.to_str().unwrap().to_owned(),
            file_priorities: prio,
            seed_mode: false,
            paused: false,
            stop_at_metadata: false,
        }))
        .await
        .unwrap()
    {
        Response::Added { torrent } => torrent,
        other => panic!("unexpected reply {other:?}"),
    }
}

async fn status(engine: &EngineProcess, torrent: &str) -> TorrentStatus {
    match engine.request(Command::Status).await.unwrap() {
        Response::Status { torrents } => torrents
            .into_iter()
            .find(|t| t.torrent == torrent)
            .expect("torrent is listed"),
        other => panic!("unexpected reply {other:?}"),
    }
}

async fn wait_for_state(engine: &EngineProcess, torrent: &str, want: &[TorrentState]) {
    let result = tokio::time::timeout(WAIT, async {
        loop {
            let s = status(engine, torrent).await;
            assert_eq!(s.error, None, "torrent error");
            if want.contains(&s.state) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if result.is_err() {
        panic!(
            "torrent never reached {want:?}; last status {:?}",
            status(engine, torrent).await
        );
    }
}

async fn file_indexes(engine: &EngineProcess, torrent: &str) -> (usize, Vec<u8>) {
    let Response::Files { files } = engine
        .request(Command::Files {
            torrent: torrent.into(),
        })
        .await
        .unwrap()
    else {
        panic!("not a file list")
    };
    let b = files
        .iter()
        .find(|f| f.path.ends_with("b.bin"))
        .expect("b.bin listed")
        .index as usize;
    // Hybrid torrents pad files to piece boundaries.
    assert!(files.iter().any(|f| f.pad), "{files:?}");
    let a = files.iter().find(|f| f.path.ends_with("a.bin")).unwrap();
    assert_eq!(a.size, 300 * 1024 + 17);
    (b, vec![4; files.len()])
}

#[tokio::test]
async fn a_peer_downloads_chosen_files_then_the_rest_and_resumes_after_restart() {
    let fx = fixture();
    let (seeder, seed_port) = start(&fx.root.join("seeder-state")).await;
    let torrent = add(
        &seeder,
        Source::metainfo(&fx.metainfo),
        &fx.root.join("seed"),
        vec![],
    )
    .await;
    assert_eq!(
        torrent.len(),
        64,
        "hybrid torrents are named by the v2 hash"
    );
    wait_for_state(&seeder, &torrent, &[TorrentState::Seeding]).await;

    let leech_state = fx.root.join("leecher-state");
    let leech_dir = fx.root.join("leech");
    let (leecher, _) = start(&leech_state).await;

    // First only a.bin.
    let probe = add(&leecher, Source::metainfo(&fx.metainfo), &leech_dir, vec![]).await;
    assert_eq!(probe, torrent);
    let (b_index, mut prio) = file_indexes(&leecher, &torrent).await;
    prio[b_index] = 0;
    leecher
        .request(Command::SetFilePriorities {
            torrent: torrent.clone(),
            priorities: prio.clone(),
        })
        .await
        .unwrap();
    let mut events = leecher.subscribe();
    leecher
        .request(Command::ConnectPeer {
            torrent: torrent.clone(),
            addr: ([127, 0, 0, 1], seed_port).into(),
        })
        .await
        .unwrap();
    wait_for_state(&leecher, &torrent, &[TorrentState::Finished]).await;
    assert_eq!(std::fs::read(leech_dir.join("set/a.bin")).unwrap(), fx.a);
    assert_ne!(
        std::fs::read(leech_dir.join("set/b.bin")).ok().as_deref(),
        Some(fx.b.as_slice()),
        "b.bin was skipped"
    );
    let mut saw_file = false;
    let mut saw_finished = false;
    while let Ok(e) = events.try_recv() {
        match e {
            Event::FileCompleted { torrent: t, .. } if t == torrent => saw_file = true,
            Event::Finished { torrent: t } if t == torrent => saw_finished = true,
            _ => {}
        }
    }
    assert!(saw_file && saw_finished, "file and finish events were sent");

    // Then the rest.
    prio[b_index] = 4;
    leecher
        .request(Command::SetFilePriorities {
            torrent: torrent.clone(),
            priorities: prio,
        })
        .await
        .unwrap();
    wait_for_state(&leecher, &torrent, &[TorrentState::Seeding]).await;
    assert_eq!(std::fs::read(leech_dir.join("set/b.bin")).unwrap(), fx.b);

    leecher.shutdown(Duration::from_secs(30)).await.unwrap();
    let resume = leech_state.join("resume").join(format!("{torrent}.resume"));
    assert!(resume.is_file(), "resume data saved at shutdown");

    // A restarted engine picks up from resume data, without the seeder.
    seeder.shutdown(Duration::from_secs(30)).await.unwrap();
    let (leecher, _) = start(&leech_state).await;
    add(&leecher, Source::metainfo(&fx.metainfo), &leech_dir, vec![]).await;
    wait_for_state(&leecher, &torrent, &[TorrentState::Seeding]).await;

    // Removing a torrent removes its resume data and leaves its files.
    let mut events = leecher.subscribe();
    leecher
        .request(Command::Remove {
            torrent: torrent.clone(),
            delete_files: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Removed { torrent: t } = events.recv().await.unwrap()
                && t == torrent
            {
                return;
            }
        }
    })
    .await
    .expect("removed event");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!resume.exists());
    assert_eq!(std::fs::read(leech_dir.join("set/a.bin")).unwrap(), fx.a);
    leecher.shutdown(Duration::from_secs(30)).await.unwrap();
}

#[tokio::test]
async fn a_magnet_link_fetches_metadata_from_a_peer() {
    let fx = fixture();
    let (seeder, seed_port) = start(&fx.root.join("seeder-state")).await;
    let torrent = add(
        &seeder,
        Source::metainfo(&fx.metainfo),
        &fx.root.join("seed"),
        vec![],
    )
    .await;
    wait_for_state(&seeder, &torrent, &[TorrentState::Seeding]).await;
    for _ in 0..2 {
        seeder
            .request(Command::AddTracker {
                torrent: torrent.clone(),
                url: "http://127.0.0.1:9/announce".into(),
            })
            .await
            .unwrap();
    }

    let (leecher, _) = start(&fx.root.join("leecher-state")).await;
    let magnet = format!("magnet:?xt=urn:btmh:1220{torrent}&dn=set");
    let got = add(
        &leecher,
        Source::Magnet { uri: magnet },
        &fx.root.join("leech"),
        vec![],
    )
    .await;
    assert_eq!(got, torrent);
    let err = leecher
        .request(Command::Files {
            torrent: torrent.clone(),
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("metadata"), "{err}");

    leecher
        .request(Command::ConnectPeer {
            torrent: torrent.clone(),
            addr: ([127, 0, 0, 1], seed_port).into(),
        })
        .await
        .unwrap();
    wait_for_state(&leecher, &torrent, &[TorrentState::Seeding]).await;
    assert_eq!(
        std::fs::read(fx.root.join("leech/set/b.bin")).unwrap(),
        fx.b
    );
    file_indexes(&leecher, &torrent).await;
    // All-time totals, which Nunatak adds up as the contribution. The
    // engine updates them about once a second.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let down = status(&leecher, &torrent).await.all_time_download;
        let up = status(&seeder, &torrent).await.all_time_upload;
        if down >= fx.b.len() as u64 && up > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "totals did not grow: downloaded {down}, uploaded {up}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    leecher.shutdown(Duration::from_secs(30)).await.unwrap();
    seeder.shutdown(Duration::from_secs(30)).await.unwrap();
}

#[tokio::test]
async fn bad_requests_get_errors_not_crashes() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = start(dir.path()).await;
    let expect_err = |r: Result<Response, nunatak_engine_proto::client::ClientError>| {
        r.expect_err("should fail").to_string()
    };

    let e = expect_err(
        engine
            .request(Command::Pause {
                torrent: "00".into(),
            })
            .await,
    );
    assert!(e.contains("no such torrent"), "{e}");
    let e = expect_err(
        engine
            .request(Command::AddTracker {
                torrent: "00".into(),
                url: "file:///etc/passwd".into(),
            })
            .await,
    );
    assert!(e.contains("tracker URL"), "{e}");
    let e = expect_err(
        engine
            .request(Command::AddTracker {
                torrent: "00".into(),
                url: "udp://127.0.0.1:1/announce".into(),
            })
            .await,
    );
    assert!(e.contains("no such torrent"), "{e}");
    let e = expect_err(
        engine
            .request(Command::Add(AddTorrent {
                source: Source::metainfo(b"not bencode"),
                save_path: "/tmp".into(),
                file_priorities: vec![],
                seed_mode: false,
                paused: false,
                stop_at_metadata: false,
            }))
            .await,
    );
    assert!(!e.is_empty());
    let e = expect_err(
        engine
            .request(Command::Add(AddTorrent {
                source: Source::Magnet {
                    uri: "magnet:?dn=nothing".into(),
                },
                save_path: "/tmp".into(),
                file_priorities: vec![],
                seed_mode: false,
                paused: false,
                stop_at_metadata: false,
            }))
            .await,
    );
    assert!(e.contains("magnet"), "{e}");

    // Still alive.
    assert!(matches!(
        engine.request(Command::Status).await.unwrap(),
        Response::Status { .. }
    ));
    let status = engine.shutdown(Duration::from_secs(30)).await.unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn a_torrent_keeps_seeding_after_its_files_are_moved_and_it_is_pointed_at_them() {
    let fx = fixture();
    let (engine, _) = start(&fx.root.join("state")).await;
    let torrent = add(
        &engine,
        Source::metainfo(&fx.metainfo),
        &fx.root.join("seed"),
        vec![],
    )
    .await;
    wait_for_state(&engine, &torrent, &[TorrentState::Seeding]).await;
    let old = fx.root.join("seed");
    assert_eq!(
        status(&engine, &torrent).await.save_path,
        old.to_str().unwrap()
    );

    // Copy the files elsewhere, as a migration would, then repoint.
    let new = fx.root.join("archive");
    std::fs::create_dir_all(new.join("set")).unwrap();
    for f in ["a.bin", "b.bin"] {
        std::fs::copy(old.join("set").join(f), new.join("set").join(f)).unwrap();
    }
    engine
        .request(Command::SetSavePath {
            torrent: torrent.clone(),
            save_path: new.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        while status(&engine, &torrent).await.save_path != new.to_str().unwrap() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("save path changed");

    // The old copy can go; a full check finds every piece in the new place.
    std::fs::remove_dir_all(&old).unwrap();
    engine
        .request(Command::Recheck {
            torrent: torrent.clone(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    wait_for_state(&engine, &torrent, &[TorrentState::Seeding]).await;
    let s = status(&engine, &torrent).await;
    assert_eq!(s.progress_ppm, 1_000_000, "{s:?}");
    assert!(!old.exists(), "nothing was written back to the old folder");

    let e = engine
        .request(Command::SetSavePath {
            torrent: torrent.clone(),
            save_path: String::new(),
        })
        .await
        .expect_err("empty path refused");
    assert!(e.to_string().contains("empty"));
    engine.shutdown(Duration::from_secs(30)).await.unwrap();
}

#[tokio::test]
async fn configuring_a_running_engine_moves_its_listen_port() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, first) = start(dir.path()).await;
    // A port that was free a moment ago.
    let wanted = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    assert_ne!(wanted, first);
    let mut events = engine.subscribe();
    let moved = Settings {
        listen_interfaces: format!("127.0.0.1:{wanted}"),
        ..settings()
    };
    assert_eq!(
        engine.request(Command::Configure(moved)).await.unwrap(),
        Response::Done
    );
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Listening { port, .. } = events.recv().await.unwrap()
                && port == wanted
            {
                return;
            }
        }
    })
    .await
    .expect("engine did not move to the new port");
    engine.shutdown(Duration::from_secs(10)).await.unwrap();
}

#[tokio::test]
async fn a_paused_session_transfers_nothing_until_resumed() {
    let fx = fixture();
    let (seeder, seed_port) = start(&fx.root.join("seeder-state")).await;
    let torrent = add(
        &seeder,
        Source::metainfo(&fx.metainfo),
        &fx.root.join("seed"),
        vec![],
    )
    .await;
    wait_for_state(&seeder, &torrent, &[TorrentState::Seeding]).await;

    let (leecher, _) = start(&fx.root.join("leecher-state")).await;
    let held = Settings {
        paused: true,
        ..settings()
    };
    leecher.request(Command::Configure(held)).await.unwrap();
    add(
        &leecher,
        Source::metainfo(&fx.metainfo),
        &fx.root.join("leech"),
        vec![],
    )
    .await;
    let connect = Command::ConnectPeer {
        torrent: torrent.clone(),
        addr: ([127, 0, 0, 1], seed_port).into(),
    };
    // Refused or ignored while paused; either way nothing moves.
    let _ = leecher.request(connect.clone()).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(status(&leecher, &torrent).await.total_wanted_done, 0);

    leecher
        .request(Command::Configure(settings()))
        .await
        .unwrap();
    leecher.request(connect).await.unwrap();
    wait_for_state(
        &leecher,
        &torrent,
        &[TorrentState::Finished, TorrentState::Seeding],
    )
    .await;
    seeder.shutdown(Duration::from_secs(10)).await.unwrap();
    leecher.shutdown(Duration::from_secs(10)).await.unwrap();
}

#[tokio::test]
async fn the_engine_makes_a_torrent_of_files_on_disk_and_seeds_it() {
    let fx = fixture();
    let dir = fx.root.join("seed");
    let (engine, _) = start(&fx.root.join("state")).await;
    let reply = engine
        .request(Command::CreateTorrent {
            path: dir.join("set").to_string_lossy().into_owned(),
            piece_size: 0,
        })
        .await
        .unwrap();
    let Response::Created { torrent, metainfo } = reply else {
        panic!("unexpected reply {reply:?}");
    };
    assert_eq!(torrent.len(), 64);
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(metainfo)
        .unwrap();
    let added = engine
        .request(Command::Add(AddTorrent {
            source: Source::metainfo(&bytes),
            save_path: dir.to_string_lossy().into_owned(),
            file_priorities: vec![],
            seed_mode: false,
            paused: false,
            stop_at_metadata: false,
        }))
        .await
        .unwrap();
    assert_eq!(
        added,
        Response::Added {
            torrent: torrent.clone()
        }
    );
    wait_for_state(&engine, &torrent, &[TorrentState::Seeding]).await;

    let missing = engine
        .request(Command::CreateTorrent {
            path: fx.root.join("nothing").to_string_lossy().into_owned(),
            piece_size: 0,
        })
        .await;
    assert!(missing.is_err());
    engine.shutdown(Duration::from_secs(10)).await.unwrap();
}

async fn files(engine: &EngineProcess, torrent: &str) -> Vec<nunatak_engine_proto::FileInfo> {
    match engine
        .request(Command::Files {
            torrent: torrent.into(),
        })
        .await
        .unwrap()
    {
        Response::Files { files } => files,
        other => panic!("unexpected reply {other:?}"),
    }
}

#[tokio::test]
async fn a_magnet_stops_at_metadata_and_a_finished_file_moves_and_keeps_seeding() {
    let fx = fixture();
    let (seeder, seed_port) = start(&fx.root.join("seeder-state")).await;
    let torrent = add(
        &seeder,
        Source::metainfo(&fx.metainfo),
        &fx.root.join("seed"),
        vec![],
    )
    .await;
    wait_for_state(&seeder, &torrent, &[TorrentState::Seeding]).await;

    let (leecher, leech_port) = start(&fx.root.join("leecher-state")).await;
    let leech_dir = fx.root.join("leech");
    let magnet = format!("magnet:?xt=urn:btmh:1220{torrent}&dn=set");
    leecher
        .request(Command::Add(AddTorrent {
            source: Source::Magnet { uri: magnet },
            save_path: leech_dir.to_str().unwrap().to_owned(),
            file_priorities: vec![],
            seed_mode: false,
            paused: false,
            stop_at_metadata: true,
        }))
        .await
        .unwrap();
    leecher
        .request(Command::ConnectPeer {
            torrent: torrent.clone(),
            addr: ([127, 0, 0, 1], seed_port).into(),
        })
        .await
        .unwrap();
    // The metadata arrives and the torrent pauses before fetching data.
    tokio::time::timeout(WAIT, async {
        loop {
            let s = status(&leecher, &torrent).await;
            if s.has_metadata && s.paused {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("paused at metadata");
    assert!(files(&leecher, &torrent).await.iter().all(|f| f.done == 0));

    // Only a.bin, then resume.
    let (b_index, mut prio) = file_indexes(&leecher, &torrent).await;
    prio[b_index] = 0;
    leecher
        .request(Command::SetFilePriorities {
            torrent: torrent.clone(),
            priorities: prio,
        })
        .await
        .unwrap();
    leecher
        .request(Command::Resume {
            torrent: torrent.clone(),
        })
        .await
        .unwrap();
    leecher
        .request(Command::ConnectPeer {
            torrent: torrent.clone(),
            addr: ([127, 0, 0, 1], seed_port).into(),
        })
        .await
        .unwrap();
    wait_for_state(&leecher, &torrent, &[TorrentState::Finished]).await;
    let listed = files(&leecher, &torrent).await;
    let a = listed.iter().find(|f| f.path.ends_with("a.bin")).unwrap();
    assert_eq!(a.done, a.size, "per-file progress");
    let b = listed.iter().find(|f| f.path.ends_with("b.bin")).unwrap();
    assert!(b.done < b.size);

    // Move a.bin to another folder by absolute path.
    let elsewhere = fx.root.join("archive/set/a.bin");
    std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
    let mut events = leecher.subscribe();
    leecher
        .request(Command::RenameFile {
            torrent: torrent.clone(),
            index: a.index,
            path: elsewhere.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            match events.recv().await.unwrap() {
                Event::FileRenamed {
                    torrent: t,
                    index,
                    path,
                } if t == torrent => {
                    assert_eq!(index, a.index);
                    assert_eq!(path, elsewhere.to_str().unwrap());
                    return;
                }
                Event::FileRenameFailed { message, .. } => panic!("rename failed: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("renamed event");
    assert_eq!(std::fs::read(&elsewhere).unwrap(), fx.a);
    assert!(!leech_dir.join("set/a.bin").exists());
    let moved = files(&leecher, &torrent).await;
    let a2 = moved.iter().find(|f| f.index == a.index).unwrap();
    assert_eq!(a2.path, elsewhere.to_str().unwrap());
    assert_eq!(a2.done, a2.size);

    // A third peer can still fetch a.bin from the moved copy.
    seeder.shutdown(Duration::from_secs(30)).await.unwrap();
    let (third, _) = start(&fx.root.join("third-state")).await;
    let third_dir = fx.root.join("third");
    add(&third, Source::metainfo(&fx.metainfo), &third_dir, vec![]).await;
    let (b3, mut prio3) = file_indexes(&third, &torrent).await;
    prio3[b3] = 0;
    third
        .request(Command::SetFilePriorities {
            torrent: torrent.clone(),
            priorities: prio3,
        })
        .await
        .unwrap();
    third
        .request(Command::ConnectPeer {
            torrent: torrent.clone(),
            addr: ([127, 0, 0, 1], leech_port).into(),
        })
        .await
        .unwrap();
    wait_for_state(&third, &torrent, &[TorrentState::Finished]).await;
    assert_eq!(std::fs::read(third_dir.join("set/a.bin")).unwrap(), fx.a);

    third.shutdown(Duration::from_secs(30)).await.unwrap();
    leecher.shutdown(Duration::from_secs(30)).await.unwrap();
}

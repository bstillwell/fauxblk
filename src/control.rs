//! Control socket for a running drive. One JSON request per line, one JSON
//! response per line, so it's easy to poke at with `socat` too.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::drive::Drive;
use crate::fault::Fault;
use crate::state::{DriveState, sidecar_path};

pub const DEFAULT_RUN_DIR: &str = "/run/fauxblk";
/// Where `list --all` and `remove` look for drives by name.
pub const DEFAULT_DRIVE_DIR: &str = "/var/lib/fauxblk";
const SIDECAR_SUFFIX: &str = ".fauxblk.json";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    Status,
    Inject { fault: Fault },
    Clear { kind: Option<String> },
    Stop,
}

/// Called when a client asks the drive to shut down.
pub type StopFn = Arc<dyn Fn() + Send + Sync>;

pub fn run_dir() -> PathBuf {
    std::env::var_os("FAUXBLK_RUN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_DIR))
}

pub fn socket_for(name: &str) -> PathBuf {
    run_dir().join(format!("{name}.sock"))
}

/// Work out the socket for a drive given its name, its backing file, or
/// the socket path itself.
pub fn resolve(drive: &str) -> Result<PathBuf> {
    let p = Path::new(drive);
    if p.extension().is_some_and(|e| e == "sock") {
        return Ok(p.to_path_buf());
    }
    let side = sidecar_path(p);
    if side.exists() {
        let st = DriveState::load(&side)?;
        return Ok(socket_for(&st.name));
    }
    Ok(socket_for(drive))
}

/// Serve requests on a background thread. The socket is removed when the
/// returned guard is dropped.
pub fn serve(drive: Arc<Drive>, path: &Path, on_stop: StopFn) -> Result<SocketGuard> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            bail!(
                "{} is in use; is this drive already running?",
                path.display()
            );
        }
        std::fs::remove_file(path)?;
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(stream) => {
                    let drive = drive.clone();
                    let on_stop = on_stop.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = handle(&drive, stream, &on_stop) {
                            log::warn!("control connection: {e:#}");
                        }
                    });
                }
                Err(e) => log::warn!("control socket accept: {e}"),
            }
        }
    });
    Ok(SocketGuard(path.to_path_buf()))
}

pub struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn handle(drive: &Drive, stream: UnixStream, on_stop: &StopFn) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 {
        let mut stop = false;
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(Request::Stop) => {
                stop = true;
                json!({ "ok": true, "result": null })
            }
            Ok(req) => match dispatch(drive, req) {
                Ok(v) => json!({ "ok": true, "result": v }),
                Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
            },
            Err(e) => json!({ "ok": false, "error": format!("bad request: {e}") }),
        };
        writeln!(out, "{resp}")?;
        line.clear();
        if stop {
            // reply first so the client isn't left hanging
            log::info!("stop requested over the control socket");
            on_stop();
            break;
        }
    }
    Ok(())
}

fn dispatch(drive: &Drive, req: Request) -> Result<Value> {
    match req {
        Request::Status => Ok(status(drive)),
        Request::Inject { fault } => {
            let msg = drive.inject(&fault)?;
            log::info!("injected fault: {msg}");
            Ok(Value::String(msg))
        }
        Request::Clear { kind } => {
            drive.clear_faults(kind.as_deref())?;
            log::info!("cleared faults: {}", kind.as_deref().unwrap_or("all"));
            Ok(Value::Null)
        }
        Request::Stop => unreachable!("handled by the connection loop"),
    }
}

pub fn status(drive: &Drive) -> Value {
    let poh = drive.power_on_secs();
    let temp = drive.temperature_c();
    let geom = drive.geom();
    // Filesystem and /proc lookups first: the request path takes the state
    // lock, so it mustn't be held across syscalls.
    let unit = systemd_unit();
    let backing = drive
        .backing_path()
        .canonicalize()
        .unwrap_or_else(|_| drive.backing_path().to_path_buf());
    let st = drive.state();
    let f = &st.faults;
    let defects: Vec<Value> = f
        .defects
        .iter()
        .take(32)
        .map(|(&p, d)| json!({ "lba": geom.first_lba(p), "defect": d }))
        .collect();
    let attached = drive.attached();
    json!({
        "name": st.name,
        "pid": std::process::id(),
        "unit": unit,
        "backing": backing,
        "size_bytes": st.size_bytes(),
        "block_dev": attached.as_ref().map(|a| format!("/dev/ublkb{}", a.ublk_id)),
        "mgmt_dev": attached.and_then(|a| a.mgmt_dev),
        "class": st.profile.class.to_string(),
        "profile": st.profile.name,
        "model": st.profile.identity.model,
        "serial": st.serial,
        "power_on_hours": poh / 3600,
        "power_cycles": st.counters.power_cycles,
        "sectors_read": st.counters.sectors_read,
        "sectors_written": st.counters.sectors_written,
        "temperature_c": temp,
        "pending_sectors": f.pending(),
        "defect_count": f.defects.len(),
        "defects": defects,
        "errors": f.counters,
        "error_log": f.error_log.iter().rev().take(8).collect::<Vec<_>>(),
        "dead": f.dead,
        "read_only": f.read_only,
        "latency": f.latency,
        "wear": f.wear,
        "aging": f.aging,
        "lateness": drive.lateness(),
    })
}

/// The systemd service we're running under, if any.
fn systemd_unit() -> Option<String> {
    let cg = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    cg.lines()
        .filter_map(|l| l.rsplit('/').next())
        .find(|c| c.ends_with(".service"))
        .map(str::to_string)
}

/// Send one request to a running drive.
pub fn request(socket: &Path, req: &Request) -> Result<Value> {
    let stream = UnixStream::connect(socket).with_context(|| {
        format!(
            "connecting to {} (is the drive running, and do you have permission?)",
            socket.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut w = stream.try_clone()?;
    writeln!(w, "{}", serde_json::to_string(req)?)?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let resp: Value = serde_json::from_str(&line).context("bad response from drive")?;
    if resp["ok"].as_bool() == Some(true) {
        Ok(resp["result"].clone())
    } else {
        bail!("{}", resp["error"].as_str().unwrap_or("unknown error"))
    }
}

/// Status of every drive with a live socket in `run_dir`, sorted by name.
/// Sockets left behind by a drive that died are skipped.
pub fn running(run_dir: &Path) -> Vec<Value> {
    let mut socks: Vec<PathBuf> = match std::fs::read_dir(run_dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "sock"))
            .collect(),
        Err(_) => return Vec::new(),
    };
    socks.sort();
    socks
        .iter()
        .filter_map(|sock| match request(sock, &Request::Status) {
            Ok(st) => Some(st),
            Err(e) => {
                log::debug!("skipping {}: {e:#}", sock.display());
                None
            }
        })
        .collect()
}

/// Drives in `dir`, found by their sidecar files, sorted by path. Says
/// nothing about whether they're running.
pub fn drives_in(dir: &Path) -> Result<Vec<(PathBuf, DriveState)>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in rd {
        let side = entry?.path();
        let Some(image) = side
            .to_str()
            .and_then(|s| s.strip_suffix(SIDECAR_SUFFIX))
            .map(PathBuf::from)
        else {
            continue;
        };
        if !image.exists() {
            log::warn!("{} has no image next to it", side.display());
            continue;
        }
        match DriveState::load(&side) {
            Ok(st) => out.push((image, st)),
            Err(e) => log::warn!("{e:#}"),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// A drive found by [`locate`].
pub struct Located {
    pub image: PathBuf,
    pub state: DriveState,
    pub socket: PathBuf,
    /// Its status, if it's running.
    pub running: Option<Value>,
}

/// Find a drive by image path, by the name of a running drive, or by name
/// in `dir`.
pub fn locate(drive: &str, run_dir: &Path, dir: &Path) -> Result<Located> {
    let by_path = Path::new(drive);
    if sidecar_path(by_path).exists() {
        return located(by_path.to_path_buf(), run_dir);
    }
    let sock = run_dir.join(format!("{drive}.sock"));
    if let Ok(st) = request(&sock, &Request::Status) {
        let Some(image) = st["backing"].as_str() else {
            bail!("{drive} is running but didn't say where its image is; give the path instead");
        };
        return located(PathBuf::from(image), run_dir);
    }
    let in_dir = dir.join(format!("{drive}.img"));
    if sidecar_path(&in_dir).exists() {
        return located(in_dir, run_dir);
    }
    bail!(
        "no drive called {drive}: it isn't running and there's no {}",
        in_dir.display()
    )
}

fn located(image: PathBuf, run_dir: &Path) -> Result<Located> {
    let state = DriveState::load(&sidecar_path(&image))?;
    let socket = run_dir.join(format!("{}.sock", state.name));
    let canon = image.canonicalize().ok();
    // Only count it as running if the drive on that socket is this image.
    // Drives too old to report their image get the benefit of the doubt.
    let running = request(&socket, &Request::Status).ok().filter(|st| {
        st["backing"]
            .as_str()
            .is_none_or(|b| canon.as_deref() == Some(Path::new(b)))
    });
    Ok(Located {
        image,
        state,
        socket,
        running,
    })
}

/// Delete a stopped drive's image and state.
pub fn delete(image: &Path) -> Result<()> {
    let side = sidecar_path(image);
    std::fs::remove_file(image).with_context(|| format!("removing {}", image.display()))?;
    std::fs::remove_file(&side).with_context(|| format!("removing {}", side.display()))?;
    let _ = std::fs::remove_file(side.with_extension("json.tmp"));
    Ok(())
}

/// Wait for a stopping drive to finish. Its socket is the last thing to go,
/// after the devices are torn down and the state is saved.
pub fn wait_gone(socket: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while socket.exists() {
        if Instant::now() > deadline {
            bail!("timed out waiting for {} to go away", socket.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backing::Backing;
    use crate::drive::DriveOptions;
    use crate::profile::Profile;

    #[test]
    fn inject_and_status_over_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("d.img");
        let st = DriveState::new("d", Profile::find("generic-hdd").unwrap());
        Backing::create(&img, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&img)).unwrap();
        let drive = Arc::new(
            Drive::open_with(
                &img,
                &DriveOptions {
                    timing: false,
                    ..Default::default()
                },
            )
            .unwrap(),
        );

        let sock = dir.path().join("d.sock");
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stopped.clone();
        let guard = serve(
            drive,
            &sock,
            Arc::new(move || flag.store(true, std::sync::atomic::Ordering::SeqCst)),
        )
        .unwrap();
        let fault: Fault =
            serde_json::from_str(r#"{"kind":"defect","defect":"pending","lba":100,"count":2}"#)
                .unwrap();
        request(&sock, &Request::Inject { fault }).unwrap();
        let s = request(&sock, &Request::Status).unwrap();
        assert_eq!(s["pending_sectors"], 2);
        assert_eq!(s["defects"][0]["lba"], 96);
        assert_eq!(s["pid"], std::process::id());
        assert_eq!(s["backing"], img.canonicalize().unwrap().to_str().unwrap());
        assert!(s["block_dev"].is_null());

        let err = request(
            &sock,
            &Request::Clear {
                kind: Some("nonsense".into()),
            },
        );
        assert!(err.is_err());
        request(&sock, &Request::Clear { kind: None }).unwrap();
        assert_eq!(
            request(&sock, &Request::Status).unwrap()["pending_sectors"],
            0
        );

        // a second server on the same socket is refused
        let drive2 = Arc::new(
            Drive::open_with(
                &img,
                &DriveOptions {
                    timing: false,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        assert!(serve(drive2, &sock, Arc::new(|| {})).is_err());

        // a socket nobody is listening on any more doesn't show up
        drop(std::os::unix::net::UnixListener::bind(dir.path().join("stale.sock")).unwrap());
        let live = running(dir.path());
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["name"], "d");
        let found = drives_in(dir.path()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, img);
        assert_eq!(found[0].1.name, "d");
        assert!(drives_in(&dir.path().join("nope")).unwrap().is_empty());

        let by_path = locate(img.to_str().unwrap(), dir.path(), dir.path()).unwrap();
        assert!(by_path.running.is_some());
        let by_name = locate("d", dir.path(), Path::new("/nonexistent")).unwrap();
        assert_eq!(by_name.image, img.canonicalize().unwrap());
        assert!(locate("other", dir.path(), dir.path()).is_err());

        request(&sock, &Request::Stop).unwrap();
        // The server replies before it calls on_stop, so give it a moment.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stopped.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "on_stop never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(guard);
        assert!(!sock.exists());
        wait_gone(&sock, Duration::from_secs(1)).unwrap();

        // stopped: found by name in the drive directory, then deleted
        let gone = locate("d", dir.path(), dir.path()).unwrap();
        assert!(gone.running.is_none());
        delete(&gone.image).unwrap();
        assert!(!img.exists() && !sidecar_path(&img).exists());
        assert!(locate("d", dir.path(), dir.path()).is_err());
    }
}

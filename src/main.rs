use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use fauxblk::backing::Backing;
use fauxblk::control::{self, Request};
use fauxblk::drive::DriveOptions;
use fauxblk::fault::{Defect, Fault};
use fauxblk::profile::{self, Profile};
use fauxblk::size::Capacity;
use fauxblk::state::{DriveState, sidecar_path};

#[derive(Parser)]
#[command(version, about = "Emulated SATA/NVMe/SMR drives on top of ublk")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a new drive backed by a sparse file
    Create {
        /// Path of the backing file to create
        backing: PathBuf,
        /// Builtin profile name or path to a profile TOML
        #[arg(short, long, default_value = "generic-hdd")]
        profile: String,
        /// Override the profile's capacity (e.g. 4TB)
        #[arg(short, long)]
        capacity: Option<Capacity>,
        /// Override a profile field, e.g. --set hdd.outer_mbps=250
        #[arg(long = "set", value_name = "KEY=VALUE")]
        overrides: Vec<String>,
        /// Drive name; defaults to the backing file's stem
        #[arg(short, long)]
        name: Option<String>,
    },
    /// Show what's known about a drive
    Info { backing: PathBuf },
    /// Bring a drive up as a ublk block device and serve it until killed
    Run {
        backing: PathBuf,
        /// ublk device id to request; the kernel picks one by default
        #[arg(long, default_value_t = -1, allow_hyphen_values = true)]
        id: i32,
        /// Skip media timing emulation and run as fast as possible
        #[arg(long)]
        no_timing: bool,
        /// Run self-tests this many times faster than the real drive
        #[arg(long, default_value_t = 1.0)]
        selftest_speedup: f64,
    },
    /// Inject a fault into a running drive
    Inject {
        /// Drive name, backing file, or control socket
        drive: String,
        #[command(subcommand)]
        fault: InjectCmd,
    },
    /// Show a running drive's health and injected faults
    Status {
        drive: String,
        /// Print the raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Clear injected faults (all of them, or one kind: defects, latency,
    /// hang, die, read-only, wear, aging)
    Clear { drive: String, kind: Option<String> },
    /// List running drives
    #[command(visible_alias = "ls")]
    List {
        /// Also list stopped drives in --dir
        #[arg(short, long)]
        all: bool,
        /// Where to look for stopped drives
        #[arg(long, default_value = control::DEFAULT_DRIVE_DIR)]
        dir: PathBuf,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Shut a running drive down
    Stop {
        drive: String,
        /// Seconds to wait for it to finish
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Return as soon as the drive has been told to stop
        #[arg(long)]
        no_wait: bool,
    },
    /// Delete a drive's image and state
    #[command(visible_alias = "rm")]
    Remove {
        /// Drive name or image path
        drive: String,
        /// Stop the drive first if it's running
        #[arg(short, long)]
        force: bool,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
        /// Where to look for drives given by name
        #[arg(long, default_value = control::DEFAULT_DRIVE_DIR)]
        dir: PathBuf,
    },
    /// List or show drive profiles
    #[command(subcommand)]
    Profiles(ProfilesCmd),
}

#[derive(Subcommand)]
enum InjectCmd {
    /// Sectors that can't be read until they're rewritten
    Pending(SectorArgs),
    /// Sectors that read slowly but succeed
    Marginal(SectorArgs),
    /// Sectors that can't be read or reallocated
    Bad(SectorArgs),
    /// Flip bits in stored data
    Bitrot {
        #[command(flatten)]
        at: SectorArgs,
        /// Bits to flip per physical sector
        #[arg(long, default_value_t = 1)]
        bits: u64,
        /// Have ECC catch it (the sector goes pending) instead of returning
        /// bad data silently
        #[arg(long)]
        detected: bool,
    },
    /// Add latency to a fraction of requests
    Latency {
        #[arg(long)]
        ms: u64,
        #[arg(long, default_value_t = 1.0)]
        probability: f64,
    },
    /// Stop completing I/O for a while
    Hang {
        #[arg(long)]
        secs: u64,
    },
    /// Fail all I/O
    Die,
    /// Refuse writes
    ReadOnly,
    /// Set NVMe wear level
    Wear {
        #[arg(long)]
        percent_used: u8,
        #[arg(long)]
        available_spare: Option<u8>,
    },
    /// Develop new bad sectors over time
    Aging {
        #[arg(long, default_value_t = 0.0)]
        per_tb_read: f64,
        #[arg(long, default_value_t = 0.0)]
        per_hour: f64,
    },
}

#[derive(clap::Args)]
struct SectorArgs {
    /// Logical block address
    #[arg(long)]
    lba: u64,
    /// Number of physical sectors
    #[arg(long, default_value_t = 1)]
    count: u64,
}

impl InjectCmd {
    fn into_fault(self) -> Fault {
        let defect = |defect, a: SectorArgs| Fault::Defect {
            defect,
            lba: a.lba,
            count: a.count,
        };
        match self {
            InjectCmd::Pending(a) => defect(Defect::Pending, a),
            InjectCmd::Marginal(a) => defect(Defect::Marginal, a),
            InjectCmd::Bad(a) => defect(Defect::Bad, a),
            InjectCmd::Bitrot { at, bits, detected } => Fault::Bitrot {
                lba: at.lba,
                count: at.count,
                bits,
                detected,
            },
            InjectCmd::Latency { ms, probability } => Fault::Latency { ms, probability },
            InjectCmd::Hang { secs } => Fault::Hang { secs },
            InjectCmd::Die => Fault::Die,
            InjectCmd::ReadOnly => Fault::ReadOnly,
            InjectCmd::Wear {
                percent_used,
                available_spare,
            } => Fault::Wear {
                percent_used,
                available_spare,
            },
            InjectCmd::Aging {
                per_tb_read,
                per_hour,
            } => Fault::Aging {
                per_tb_read,
                per_hour,
            },
        }
    }
}

#[derive(Subcommand)]
enum ProfilesCmd {
    /// List builtin profiles
    List,
    /// Print a profile as TOML
    Show { name: String },
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Create {
            backing,
            profile,
            capacity,
            overrides,
            name,
        } => create(&backing, &profile, capacity, &overrides, name),
        Cmd::Info { backing } => info(&backing),
        Cmd::Run {
            backing,
            id,
            no_timing,
            selftest_speedup,
        } => run(
            &backing,
            id,
            DriveOptions {
                timing: !no_timing,
                selftest_speedup,
            },
        ),
        Cmd::Inject { drive, fault } => {
            let msg = control::request(
                &control::resolve(&drive)?,
                &Request::Inject {
                    fault: fault.into_fault(),
                },
            )?;
            println!("{}", msg.as_str().unwrap_or_default());
            Ok(())
        }
        Cmd::Status { drive, json } => {
            let s = control::request(&control::resolve(&drive)?, &Request::Status)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                print_status(&s);
            }
            Ok(())
        }
        Cmd::Clear { drive, kind } => {
            control::request(&control::resolve(&drive)?, &Request::Clear { kind })?;
            Ok(())
        }
        Cmd::List { all, dir, json } => list(all.then_some(dir.as_path()), json),
        Cmd::Stop {
            drive,
            timeout,
            no_wait,
        } => {
            let sock = control::resolve(&drive)?;
            let st = control::request(&sock, &Request::Status)?;
            stop(&sock, &st, (!no_wait).then(|| Duration::from_secs(timeout)))
        }
        Cmd::Remove {
            drive,
            force,
            yes,
            dir,
        } => remove(&drive, force, yes, &dir),
        Cmd::Profiles(ProfilesCmd::List) => {
            let mut all = profile::builtin();
            all.sort_by(|a, b| (a.class as u8, &a.name).cmp(&(b.class as u8, &b.name)));
            for p in all {
                println!(
                    "{:<28} {:<7} {:>8}  {}",
                    p.name,
                    p.class.to_string(),
                    p.geometry.capacity.to_string(),
                    p.description
                );
            }
            Ok(())
        }
        Cmd::Profiles(ProfilesCmd::Show { name }) => {
            print!("{}", toml::to_string_pretty(&Profile::find(&name)?)?);
            Ok(())
        }
    }
}

fn create(
    backing: &Path,
    profile: &str,
    capacity: Option<Capacity>,
    overrides: &[String],
    name: Option<String>,
) -> Result<()> {
    let mut prof = Profile::find(profile)?;
    if let Some(c) = capacity {
        prof.set_capacity(c)?;
    }
    for o in overrides {
        prof.apply_override(o)?;
    }
    let name = match name {
        Some(n) => n,
        None => backing
            .file_stem()
            .and_then(|s| s.to_str())
            .context("can't derive a drive name from the backing path, use --name")?
            .to_string(),
    };
    let side = sidecar_path(backing);
    if side.exists() {
        bail!("{} already exists", side.display());
    }
    let st = DriveState::new(&name, prof);
    Backing::create(backing, st.size_bytes())
        .with_context(|| format!("creating {}", backing.display()))?;
    st.save(&side)?;
    println!(
        "created {} ({} {}, {} sectors, serial {})",
        name, st.profile.class, st.profile.identity.model, st.sectors, st.serial
    );
    Ok(())
}

fn info(backing: &Path) -> Result<()> {
    let st = DriveState::load(&sidecar_path(backing))?;
    let b = Backing::open(backing, st.size_bytes())?;
    let p = &st.profile;
    println!("name:      {}", st.name);
    println!("class:     {}", p.class);
    println!("profile:   {}", p.name);
    println!("model:     {}", p.identity.model);
    println!("firmware:  {}", p.identity.firmware);
    println!("serial:    {}", st.serial);
    println!("wwn:       {:#018x}", st.wwn);
    println!(
        "capacity:  {} ({} x {} byte sectors)",
        Capacity(st.size_bytes()),
        st.sectors,
        p.geometry.logical_block_size
    );
    println!("allocated: {}", Capacity(b.allocated_bytes()?));
    Ok(())
}

#[derive(serde::Serialize)]
struct ListRow {
    name: String,
    state: &'static str,
    class: String,
    model: String,
    size_bytes: Option<u64>,
    block_dev: Option<String>,
    mgmt_dev: Option<String>,
    image: Option<PathBuf>,
    pid: Option<u32>,
    unit: Option<String>,
}

fn list(stopped_in: Option<&Path>, json: bool) -> Result<()> {
    let str_of = |v: &serde_json::Value| v.as_str().map(str::to_string);
    let mut rows: Vec<ListRow> = control::running(&control::run_dir())
        .iter()
        .map(|s| ListRow {
            name: str_of(&s["name"]).unwrap_or_default(),
            state: "running",
            class: str_of(&s["class"]).unwrap_or_default(),
            model: str_of(&s["model"]).unwrap_or_default(),
            size_bytes: s["size_bytes"].as_u64(),
            block_dev: str_of(&s["block_dev"]),
            mgmt_dev: str_of(&s["mgmt_dev"]),
            image: str_of(&s["backing"]).map(PathBuf::from),
            pid: s["pid"].as_u64().map(|p| p as u32),
            unit: str_of(&s["unit"]),
        })
        .collect();
    if let Some(dir) = stopped_in {
        let live: Vec<PathBuf> = rows.iter().filter_map(|r| r.image.clone()).collect();
        for (image, st) in control::drives_in(dir)? {
            let image = image.canonicalize().unwrap_or(image);
            if live.contains(&image) {
                continue;
            }
            rows.push(ListRow {
                name: st.name.clone(),
                state: "stopped",
                class: st.profile.class.to_string(),
                model: st.profile.identity.model.clone(),
                size_bytes: Some(st.size_bytes()),
                block_dev: None,
                mgmt_dev: None,
                image: Some(image),
                pid: None,
                unit: None,
            });
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        return Ok(());
    }
    let dash = |o: &Option<String>| o.clone().unwrap_or_else(|| "-".into());
    let mut table = vec![
        [
            "NAME", "STATE", "CLASS", "MODEL", "SIZE", "BLOCK", "MGMT", "IMAGE",
        ]
        .map(String::from),
    ];
    for r in &rows {
        table.push([
            r.name.clone(),
            r.state.to_string(),
            r.class.clone(),
            r.model.clone(),
            dash(&r.size_bytes.map(|b| Capacity(b).to_string())),
            dash(&r.block_dev),
            dash(&r.mgmt_dev),
            dash(&r.image.as_ref().map(|p| p.display().to_string())),
        ]);
    }
    let mut widths = [0usize; 8];
    for row in &table {
        for (w, c) in widths.iter_mut().zip(row) {
            *w = (*w).max(c.len());
        }
    }
    for row in &table {
        let line: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
    Ok(())
}

fn remove(drive: &str, force: bool, yes: bool, dir: &Path) -> Result<()> {
    use std::io::IsTerminal;

    let loc = control::locate(drive, &control::run_dir(), dir)?;
    let name = &loc.state.name;
    if loc.running.is_some() && !force {
        bail!("{name} is running; stop it first or pass --force");
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("not deleting {name} without --yes");
        }
        let size = loc.state.size_bytes();
        let allocated = Backing::open(&loc.image, size)
            .and_then(|b| b.allocated_bytes())
            .map(|a| format!(", {} allocated", Capacity(a)))
            .unwrap_or_default();
        eprint!(
            "Delete {name} ({}, {}{allocated}) at {}? [y/N] ",
            loc.state.profile.identity.model,
            Capacity(size),
            loc.image.display()
        );
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            bail!("not deleted");
        }
    }
    if let Some(st) = &loc.running {
        stop(&loc.socket, st, Some(Duration::from_secs(60)))?;
    }
    control::delete(&loc.image)?;
    println!("removed {name}");
    Ok(())
}

/// Ask a running drive to stop and optionally wait for it.
fn stop(sock: &Path, status: &serde_json::Value, wait: Option<Duration>) -> Result<()> {
    let name = status["name"].as_str().unwrap_or("drive");
    control::request(sock, &Request::Stop)?;
    match wait {
        Some(t) => {
            control::wait_gone(sock, t)?;
            println!("stopped {name}");
        }
        None => println!("stopping {name}"),
    }
    if let Some(unit) = status["unit"].as_str() {
        eprintln!(
            "note: {name} ran as {unit}; if that's enabled it will start again \
             at boot (`systemctl disable {unit}`)"
        );
    }
    Ok(())
}

/// Lateness: how far requests finished past their modeled time, with the
/// non-empty log2 buckets on one line.
fn print_lateness(l: &serde_json::Value) {
    let Some(requests) = l["requests"].as_u64() else {
        return;
    };
    let us = |n: u64| match n {
        0..1_000 => format!("{n}us"),
        1_000..1_000_000 => format!("{}ms", n / 1_000),
        _ => format!("{}s", n / 1_000_000),
    };
    println!(
        "lateness:     {requests} requests, max {}",
        us(l["max_us"].as_u64().unwrap_or(0))
    );
    let buckets: Vec<String> = l["histogram_us"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|b| match b["lt"].as_u64() {
            Some(lt) => format!("<{} {}", us(lt), b["count"]),
            None => format!(">={} {}", us(fauxblk::lateness::TOP_BUCKET_US), b["count"]),
        })
        .collect();
    if !buckets.is_empty() {
        println!("  {}", buckets.join("  "));
    }
}

fn print_status(s: &serde_json::Value) {
    let e = &s["errors"];
    println!(
        "{} ({}, {})  serial {}",
        s["name"].as_str().unwrap_or("?"),
        s["model"].as_str().unwrap_or("?"),
        s["class"].as_str().unwrap_or("?"),
        s["serial"].as_str().unwrap_or("?")
    );
    println!(
        "power on:     {}h, {} cycles",
        s["power_on_hours"], s["power_cycles"]
    );
    if let Some(t) = s["temperature_c"].as_f64() {
        println!("temperature:  {t:.0}C");
    }
    println!("pending:      {}", s["pending_sectors"]);
    println!("reallocated:  {}", e["reallocated"]);
    println!("uncorrected:  {}", e["reported_uncorrect"]);
    println!("corrected:    {}", e["corrected"]);
    println!("write faults: {}", e["write_faults"]);
    let mut active = Vec::new();
    if s["dead"] == true {
        active.push("dead".to_string());
    }
    if s["read_only"] == true {
        active.push("read-only".to_string());
    }
    if let Some(l) = s["latency"].as_array() {
        active.push(format!("latency {}ms @ {}", l[0], l[1]));
    }
    if let Some(a) = s["aging"].as_array() {
        active.push(format!("aging {}/TB {}/h", a[0], a[1]));
    }
    if let Some(w) = s["wear"].as_array() {
        active.push(format!("wear {}%", w[0]));
    }
    if !active.is_empty() {
        println!("faults:       {}", active.join(", "));
    }
    print_lateness(&s["lateness"]);
    if let Some(defects) = s["defects"].as_array().filter(|d| !d.is_empty()) {
        println!("defects ({} total):", s["defect_count"]);
        for d in defects {
            println!(
                "  lba {:>12}  {}",
                d["lba"],
                d["defect"].as_str().unwrap_or("?")
            );
        }
    }
    if let Some(log) = s["error_log"].as_array().filter(|l| !l.is_empty()) {
        println!("recent errors:");
        for r in log {
            println!(
                "  lba {:>12}  {:<12} at {}h",
                r["lba"],
                r["kind"].as_str().unwrap_or("?"),
                r["power_on_secs"].as_u64().unwrap_or(0) / 3600
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn run(backing: &Path, id: i32, opts: DriveOptions) -> Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, Ordering};

    use fauxblk::drive::{Attached, Drive};
    use fauxblk::linux::ublk;
    use signal_hook::consts::{SIGINT, SIGTERM};

    let drive = Arc::new(Drive::open_with(backing, &opts)?);
    let dev_id = Arc::new(AtomicI32::new(-1));

    // Signals and `fauxblk stop` both end up here. Stopping the ublk device
    // makes ublk::run return, and the drive is closed on the way out.
    let stop_dev = dev_id.clone();
    let shutdown: control::StopFn = Arc::new(move || {
        let id = stop_dev.load(Ordering::SeqCst);
        if id >= 0 {
            if let Err(e) = ublk::stop(id) {
                log::error!("stopping ublk device {id}: {e:#}");
            }
        } else {
            std::process::exit(1);
        }
    });

    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
    let on_signal = shutdown.clone();
    std::thread::spawn(move || {
        for sig in signals.forever() {
            log::info!("got signal {sig}, stopping");
            on_signal();
        }
    });

    let saver = drive.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(60));
            if let Err(e) = saver.save() {
                log::warn!("saving drive state: {e:#}");
            }
        }
    });

    let name = drive.state().name.clone();
    let _sock = control::serve(drive.clone(), &control::socket_for(&name), shutdown)?;
    let started_id = dev_id.clone();
    let mgmt_drive = drive.clone();
    ublk::run(drive.clone(), &ublk::UblkOptions { id }, move |id| {
        started_id.store(id, Ordering::SeqCst);
        log::info!("{name} is up as /dev/ublkb{id}");
        let mgmt_dev = match fauxblk::linux::spawn_mgmt_device(mgmt_drive.clone(), id) {
            Ok(path) => {
                log::info!("{name} management device is {path}");
                Some(path)
            }
            Err(e) => {
                log::warn!("no management device for {name}: {e:#}");
                None
            }
        };
        mgmt_drive.set_attached(Attached {
            ublk_id: id,
            mgmt_dev,
        });
    })?;
    drive.close()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run(_backing: &Path, _id: i32, _opts: DriveOptions) -> Result<()> {
    bail!("running drives needs Linux with ublk")
}

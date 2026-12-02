//! Background work. A job (build, deploy, call, walkthrough…) runs one at a time, because the
//! wallet's `storage.json` isn't safe with concurrent writers. Read-only refreshes run beside it.
//! Everything reports back to the UI as [`Msg`]s.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, anyhow, bail};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, BufReader},
    process::Command,
    sync::mpsc::{UnboundedSender, unbounded_channel},
};

use crate::{
    guest_bin,
    lez::{Lez, RepoInfo, repo_info},
    lez_call::Seed,
    network::Network,
    programs::{Guest, Programs, ProgramsInfo, programs_info, relative, state_type},
    rpc::{AccountView, Receipt, Rpc, describe_bytes, unhex},
    sequencer::{self, SeqStatus, StopTarget},
    spel::{self, SpelCall},
    state::{Deployment, Origin},
    tools::{LEZ_CALL, LEZ_DRYRUN, SPEL, Tool},
    userprogs,
    wallet::{WalletAccount, is_noise, parse_account_list, parse_json_line, parse_new_account},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub repo: RepoInfo,
    pub programs: ProgramsInfo,
    pub seq: SeqStatus,
}

pub enum Msg {
    Log(String),
    JobDone {
        name: String,
        log: PathBuf,
        result: Result<(), String>,
    },
    Status(Status),
    Accounts(Vec<WalletAccount>),
    /// Account views by id; `None` means not on chain.
    Views(BTreeMap<String, Option<AccountView>>),
    SetPayer(String),
    SetAccount(String),
    /// An actor state decoded through its spel IDL: `(account, program, bytes)` and the text.
    Decoded((String, String, Vec<u8>), String),
    Deployed(Deployment),
    /// Show this account's state in the Accounts pane: `(id, note, pda)`, the pda as
    /// `<program>/0x<seed>` when known.
    Watch(String, String, Option<String>),
    /// A call's plan to show: its title and text, and the call, when it can be sent.
    Plan {
        title: String,
        lines: Vec<String>,
        call: Option<Planned>,
    },
    /// The chain and wallet were wiped.
    ChainReset,
    Checklist(Vec<String>),
    Step(usize, StepState),
    /// The L1 node, its daemon and wallets, from logosctl.
    L1(Box<crate::l1::L1Status>),
    /// The L1 node's config, from `show_config`, or why it couldn't be read.
    L1Config(PathBuf, Result<String, String>),
}

/// What a job gets: the checkouts, the RPC, a channel to the UI, and its own log file.
pub struct Ctx {
    tx: UnboundedSender<Msg>,
    pub network: Network,
    pub lez: Lez,
    pub programs: Programs,
    pub state_dir: PathBuf,
    pub rpc: Rpc,
    pub password: String,
    log: Option<fs::File>,
    pub log_path: PathBuf,
}

pub struct CmdOut {
    pub ok: bool,
    /// The exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    pub out: String,
}

impl Ctx {
    #[expect(
        clippy::too_many_arguments,
        reason = "everything a job needs, passed once by spawn_job"
    )]
    pub fn new(
        tx: UnboundedSender<Msg>,
        network: Network,
        lez: Lez,
        programs: Programs,
        state_dir: PathBuf,
        rpc: Rpc,
        password: String,
        job: &str,
    ) -> Self {
        let logs = state_dir.join("logs");
        let _ = fs::create_dir_all(&logs);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let slug: String = job
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let log_path = logs.join(format!("{stamp}-{slug}.log"));
        Self {
            tx,
            network,
            lez,
            programs,
            state_dir,
            rpc,
            password,
            log: fs::File::create(&log_path).ok(),
            log_path,
        }
    }

    pub fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
    }

    /// To the job's log file, and to the log pane unless it's noise.
    pub fn log(&mut self, line: impl Into<String>) {
        self.write(line.into(), true);
    }

    fn write(&mut self, line: String, show: bool) {
        if let Some(file) = &mut self.log {
            let _ = writeln!(file, "{line}");
        }
        if show && !is_noise(&line) {
            self.send(Msg::Log(line));
        }
    }

    /// A command in the LEZ repo, with the wallet home and password set and the wallet's
    /// transaction dumps suppressed. `current_dir` moves it elsewhere, keeping the rest.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.lez.dir)
            .env("LEE_WALLET_HOME_DIR", self.lez.wallet_home())
            .env("LEE_WALLET_PASSWORD", &self.password)
            .env("SUPPRESS_VERBOSE_PRINTS", "1")
            .env("RISC0_DEV_MODE", "1");
        // A new session has no controlling terminal, so tools that write to /dev/tty (the risc0
        // guest build does) can't draw over the TUI.
        // SAFETY: setsid(2) is async-signal-safe, so it may run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
    }

    pub fn wallet(&self, args: &[&str]) -> Command {
        let mut command = self.command(self.lez.release_bin("wallet"));
        command.args(args);
        command
    }

    /// A `lez-call`, `lez-dryrun` or `spel` command, with `LEZ_WALLET` naming LEZ's wallet.
    pub fn tool(&self, tool: &Tool, args: &[String]) -> anyhow::Result<Command> {
        let path = tool
            .path()
            .ok_or_else(|| anyhow!("{} isn't built (key b) or on PATH", tool.name))?;
        let mut command = self.command(path);
        command
            .env("LEZ_WALLET", self.lez.release_bin("wallet"))
            .args(args);
        Ok(command)
    }

    /// Runs `command`, streaming its stdout and stderr into the log, and returns all of it.
    pub async fn run(
        &mut self,
        label: &str,
        command: Command,
    ) -> anyhow::Result<CmdOut> {
        self.run_inner(label, command, true).await
    }

    /// Like [`Self::run`], but into the job's log file only, not the log pane.
    pub async fn run_quiet(&mut self, label: &str, command: Command) -> anyhow::Result<CmdOut> {
        self.run_inner(label, command, false).await
    }

    /// Like [`Self::run`], but fails when the command does.
    pub async fn run_ok(
        &mut self,
        label: &str,
        command: Command,
    ) -> anyhow::Result<String> {
        let output = self.run(label, command).await?;
        if !output.ok {
            bail!("`{label}` failed");
        }
        Ok(output.out)
    }

    async fn run_inner(
        &mut self,
        label: &str,
        mut command: Command,
        show: bool,
    ) -> anyhow::Result<CmdOut> {
        self.write(format!("$ {label}"), show);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("couldn't start `{label}`"))?;
        let (line_tx, mut lines) = unbounded_channel();
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(forward_lines(stdout, line_tx.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(forward_lines(stderr, line_tx));
        }
        let mut out = String::new();
        while let Some(line) = lines.recv().await {
            out.push_str(&line);
            out.push('\n');
            self.write(line, show);
        }
        let status = child.wait().await?;
        if !status.success() {
            self.write(format!("`{label}` exited with {status}"), show);
        }
        Ok(CmdOut {
            ok: status.success(),
            code: status.code(),
            out,
        })
    }
}

async fn forward_lines(pipe: impl AsyncRead + Unpin, tx: UnboundedSender<String>) {
    let mut lines = BufReader::new(pipe).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send(sequencer::strip_ansi(&line)).is_err() {
            break;
        }
    }
}

// ---- Read-only refreshes ----

/// The checkouts, and the sequencer: reachable, healthy, its block and channel. For a remote
/// network there's no process of ours to find, so only the RPC is asked.
pub async fn gather_status(
    network: Network,
    lez: Lez,
    programs: Programs,
    state_dir: PathBuf,
    rpc: Rpc,
) -> Status {
    let url = rpc.url.clone();
    let blocking = tokio::task::spawn_blocking(move || {
        let port_open = sequencer::port_open(&url);
        let local = network.is_local();
        let seq = SeqStatus {
            port_open,
            managed: local.then(|| sequencer::managed_pgid(&state_dir)).flatten(),
            listener: (local && port_open).then(|| sequencer::listener_pid(&url)).flatten(),
            ..SeqStatus::default()
        };
        (repo_info(&lez), programs_info(&programs), seq)
    })
    .await;
    let (repo, programs, mut seq) = blocking.unwrap_or_default();
    if seq.port_open && rpc.healthy().await {
        seq.healthy = true;
        seq.block = rpc.last_block().await;
        seq.channel_id = rpc.channel_id().await;
    }
    Status { repo, programs, seq }
}

/// `wallet account list`, without logging.
pub async fn list_accounts(lez: &Lez, password: &str) -> anyhow::Result<Vec<WalletAccount>> {
    let output = Command::new(lez.release_bin("wallet"))
        .arg("account")
        .arg("list")
        .current_dir(&lez.dir)
        .env("LEE_WALLET_HOME_DIR", lez.wallet_home())
        .env("LEE_WALLET_PASSWORD", password)
        .stdin(Stdio::null())
        .output()
        .await?;
    Ok(parse_account_list(&String::from_utf8_lossy(&output.stdout)))
}

/// `spel inspect <account>` through `idl`, as one line of JSON: the account's actor state under
/// `program`, decoded. `None` when spel isn't built, or can't decode it.
pub async fn spel_decode(
    lez: &Lez,
    password: &str,
    idl: &Path,
    program: &str,
    account: &str,
) -> Option<String> {
    let output = Command::new(SPEL.path()?)
        .args(["--idl"])
        .arg(idl)
        .args(["--program", program, "inspect", account])
        .current_dir(&lez.dir)
        .env("LEE_WALLET_HOME_DIR", lez.wallet_home())
        .env("LEE_WALLET_PASSWORD", password)
        .env("SUPPRESS_VERBOSE_PRINTS", "1")
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_inspect(&String::from_utf8_lossy(&output.stdout))
}

/// One line of JSON from `spel inspect`'s stdout, which is just the decoded state: the
/// `(account, program): N bytes` line goes to stderr. Falls back to dropping a first line, in case
/// a spel prints it on stdout.
fn parse_inspect(stdout: &str) -> Option<String> {
    let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
    let value = parse(stdout).or_else(|| parse(stdout.split_once('\n')?.1))?;
    Some(value.to_string())
}

pub async fn fetch_views(rpc: &Rpc, ids: Vec<String>) -> BTreeMap<String, Option<AccountView>> {
    let mut views = BTreeMap::new();
    for id in ids {
        if let Ok(view) = rpc.account(&id).await {
            views.insert(id, view);
        }
    }
    views
}

// ---- Job steps ----

/// Writes lez-programs' `jz/` package where it's missing or stale, links every
/// `example_progs/*.rs` into it, and drops links (and builds) whose file is gone.
pub fn sync_example_progs(ctx: &mut Ctx) -> anyhow::Result<()> {
    if !ctx.programs.present() {
        bail!(
            "no lez-programs checkout at {} (key L to change it)",
            ctx.programs.dir.display()
        );
    }
    if ctx.programs.write_jz_package()? {
        ctx.log(format!(
            "wrote the jz guest package at {}",
            ctx.programs.jz_dir().display()
        ));
    }
    let guest_src = ctx.programs.jz_src_dir();
    for file in userprogs::sources(&userprogs::example_dir()) {
        let (name, linked) = userprogs::link(&file, &guest_src)?;
        if linked != userprogs::Linked::Unchanged {
            ctx.log(format!("linked {} as guest {name}", file.display()));
        }
    }
    for name in userprogs::prune(&guest_src) {
        // The Guests list reads the built jz guests, so drop what the build left too: the
        // program binary, the raw ELF and its dep-info file.
        let bin_dir = ctx.programs.jz_bin_dir();
        for built in [format!("{name}.bin"), name.clone(), format!("{name}.d")] {
            let _ = std::fs::remove_file(bin_dir.join(built));
        }
        ctx.log(format!("removed {name}: its file is gone"));
    }
    Ok(())
}

/// Builds the jz guests: lez-programs' `jz/` package, into lez-programs' `target/`. It runs in
/// the lez-programs checkout, so it uses that checkout's toolchain.
async fn build_jz(ctx: &mut Ctx) -> anyhow::Result<()> {
    sync_example_progs(ctx)?;
    if userprogs::sources(&userprogs::example_dir()).is_empty() {
        ctx.log("no example_progs/*.rs: no jz guests to build");
        return Ok(());
    }
    let manifest = ctx.programs.jz_manifest();
    let mut command = ctx.command("cargo");
    command
        .args(["build", "--release", "--manifest-path"])
        .arg(&manifest)
        .args(["--target-dir", "target"])
        .current_dir(&ctx.programs.dir);
    let label = format!(
        "cargo build --release --manifest-path {} --target-dir target  (in lez-programs)",
        relative(&manifest, &ctx.programs.dir).display()
    );
    ctx.run_ok(&label, command).await?;
    Ok(())
}

/// Builds lez-programs' programs (their methods crates build the guests, with no Docker), then
/// regenerates their IDLs with lez-programs' own `make idl`.
async fn build_programs(ctx: &mut Ctx) -> anyhow::Result<()> {
    let programs = ctx.programs.programs();
    if programs.is_empty() {
        ctx.log(format!(
            "no programs found in {}: nothing of lez-programs to build",
            ctx.programs.dir.display()
        ));
        return Ok(());
    }
    let mut args = vec!["build".to_owned(), "--release".to_owned()];
    for program in &programs {
        args.extend(["-p".to_owned(), program.methods.clone()]);
    }
    let mut command = ctx.command("cargo");
    command.args(&args).current_dir(&ctx.programs.dir);
    ctx.run_ok(&format!("cargo {}  (in lez-programs)", args.join(" ")), command)
        .await?;
    let mut command = ctx.command("make");
    command.arg("idl").current_dir(&ctx.programs.dir);
    ctx.run_ok("make idl  (in lez-programs)", command).await?;
    Ok(())
}

/// Generates a spel IDL for each jz guest, with `spel generate-idl` over a one-file crate whose
/// `src/lib.rs` links to the guest's source: `jz/idl/<guest>.json`. A guest whose message isn't an
/// `enum Message` gets none, and is called with `lez-call` instead. Drops IDLs whose source is gone.
pub async fn build_jz_idls(ctx: &mut Ctx) -> anyhow::Result<()> {
    if SPEL.path().is_none() {
        ctx.log("spel isn't built: no IDLs for the jz guests, so they're called with lez-call");
        return Ok(());
    }
    let idl_dir = ctx.programs.jz_idl_dir();
    fs::create_dir_all(idl_dir.join("src"))?;
    let mut names = Vec::new();
    for file in userprogs::sources(&userprogs::example_dir()) {
        let name = userprogs::guest_name(&file)?;
        let dir = ctx.programs.jz_idl_crate(&name);
        fs::create_dir_all(dir.join("src"))?;
        fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )?;
        let link = dir.join("src/lib.rs");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(fs::canonicalize(&file)?, &link)?;
        let state = state_type(&fs::read_to_string(&file)?);
        let mut generated = None;
        let mut error = String::new();
        // With the state type when the source names one, then without: spel refuses a state it
        // can't describe, and an IDL without the state still encodes every message.
        let attempts = match state.as_deref() {
            Some(state) => vec![Some(state), None],
            None => vec![None],
        };
        for state in attempts {
            let mut args = vec![
                "generate-idl".to_owned(),
                dir.display().to_string(),
                "--message".to_owned(),
                "Message".to_owned(),
            ];
            if let Some(state) = state {
                args.extend(["--state".to_owned(), state.to_owned()]);
            }
            let output = ctx.tool(&SPEL, &args)?.output().await?;
            if output.status.success() {
                generated = Some(output.stdout);
                break;
            }
            error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        }
        match generated {
            Some(idl) => {
                fs::write(ctx.programs.jz_idl(&name), idl)?;
                names.push(name);
            }
            None => {
                let _ = fs::remove_file(ctx.programs.jz_idl(&name));
                ctx.log(format!("no spel IDL for {name} (it's called with lez-call): {error}"));
            }
        }
    }
    // Drop IDLs and crates whose source is gone.
    for entry in fs::read_dir(&idl_dir)?.flatten() {
        let path = entry.path();
        let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default().to_owned();
        if path.extension().is_some_and(|ext| ext == "json") && !names.contains(&stem) {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_dir_all(ctx.programs.jz_idl_crate(&stem));
        }
    }
    if !names.is_empty() {
        ctx.log(format!("spel IDLs for {}", names.join(", ")));
    }
    Ok(())
}

/// LEZ's wallet; lez-programs' programs and their IDLs; the jz guests; then `lez-call`,
/// `lez-dryrun` and `spel` in their own checkouts; then the jz guests' spel IDLs.
pub async fn build(ctx: &mut Ctx) -> anyhow::Result<()> {
    let mut command = ctx.command("cargo");
    command.args(["build", "--release", "-p", "wallet"]);
    ctx.run_ok("cargo build --release -p wallet  (in LEZ)", command)
        .await?;
    if !ctx.programs.present() {
        bail!(
            "no lez-programs checkout at {} (key L to change it)",
            ctx.programs.dir.display()
        );
    }
    build_programs(ctx).await?;
    // The jz package builds every example_progs file at once, so one that doesn't compile stops
    // them all. That shouldn't stop lez-programs' programs and the tools, or the walkthrough.
    if let Err(error) = build_jz(ctx).await {
        ctx.log(format!(
            "✗ the jz guests didn't build ({error:#}): the error is above. Fix the file, or move \
             it out of example_progs; the rest of the build goes on"
        ));
    }
    for tool in [LEZ_CALL, LEZ_DRYRUN, SPEL] {
        let checkout = tool.checkout();
        if !tool.has_checkout() {
            ctx.log(format!("no {} checkout at {}: not building it", tool.name, checkout.display()));
            continue;
        }
        let mut command = ctx.command("cargo");
        command
            .args(["build", "--release"])
            .args(tool.build_args)
            .current_dir(&checkout);
        let extra = if tool.build_args.is_empty() {
            String::new()
        } else {
            format!(" {}", tool.build_args.join(" "))
        };
        ctx.run_ok(
            &format!("cargo build --release{extra}  (in {})", checkout.display()),
            command,
        )
        .await?;
    }
    build_jz_idls(ctx).await
}

/// Links `file` into lez-programs' `jz/` package, builds the jz guests, and deploys it as
/// `jz_<stem>`.
pub async fn build_and_deploy(ctx: &mut Ctx, file: &Path, payer: &str) -> anyhow::Result<()> {
    let name = userprogs::guest_name(file)?;
    build_jz(ctx).await?;
    build_jz_idls(ctx).await?;
    let guest = Guest {
        bin: ctx.programs.jz_bin(&name),
        name,
        origin: Origin::Jz,
    };
    deploy(ctx, &guest, payer).await?;
    Ok(())
}

/// Starts the sequencer and waits until it answers `checkHealth`.
pub async fn start_sequencer(ctx: &mut Ctx) -> anyhow::Result<()> {
    if !ctx.network.is_local() {
        bail!("prog-tui runs only the local sequencer; {} is someone else's", ctx.network.label());
    }
    if ctx.rpc.healthy().await {
        ctx.log("a sequencer is already running and healthy");
        return Ok(());
    }
    if sequencer::port_open(&ctx.rpc.url) {
        bail!(
            "something already listens on {} but isn't a healthy sequencer",
            ctx.rpc.url
        );
    }
    let (lez, state_dir) = (ctx.lez.clone(), ctx.state_dir.clone());
    let pgid = tokio::task::spawn_blocking(move || sequencer::start(&lez, &state_dir)).await??;
    let log = sequencer::log_file(&ctx.state_dir);
    ctx.log(format!(
        "$ RISC0_DEV_MODE=1 just run-sequencer-standalone  (process group {pgid}, log {})",
        log.display()
    ));
    let started = Instant::now();
    let mut last_report = Instant::now();
    loop {
        if ctx.rpc.healthy().await {
            ctx.log(format!(
                "sequencer healthy after {}s",
                started.elapsed().as_secs()
            ));
            return Ok(());
        }
        if sequencer::managed_pgid(&ctx.state_dir).is_none() {
            bail!("the sequencer exited; see {}", log.display());
        }
        if started.elapsed() > Duration::from_mins(20) {
            bail!("the sequencer didn't become healthy within 20 minutes");
        }
        if last_report.elapsed() > Duration::from_secs(15) {
            last_report = Instant::now();
            let tail = sequencer::read_log_from(&ctx.state_dir, 0, 2048);
            let last = tail.lines().rev().find(|line| !line.trim().is_empty());
            ctx.log(format!(
                "waiting for the sequencer ({}s): {}",
                started.elapsed().as_secs(),
                last.map(sequencer::strip_ansi).unwrap_or_default()
            ));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub async fn stop_sequencer(ctx: &mut Ctx, target: StopTarget) -> anyhow::Result<()> {
    ctx.log(match target {
        StopTarget::Managed(pgid) => format!("stopping the sequencer (process group {pgid})"),
        StopTarget::External(pid) => format!("stopping the external sequencer (pid {pid})"),
    });
    let (url, state_dir) = (ctx.rpc.url.clone(), ctx.state_dir.clone());
    tokio::task::spawn_blocking(move || sequencer::stop(target, &url, &state_dir)).await??;
    ctx.log("sequencer stopped");
    Ok(())
}

/// Stop (if given), `just clean`, start: a fresh chain and an empty wallet.
pub async fn reset(ctx: &mut Ctx, stop: Option<StopTarget>) -> anyhow::Result<()> {
    if !ctx.network.is_local() {
        bail!("a remote network can't be reset from here");
    }
    if let Some(target) = stop {
        stop_sequencer(ctx, target).await?;
    }
    let mut command = ctx.command("just");
    command.arg("clean");
    let output = ctx.run("just clean", command).await?;
    if !output.ok {
        if ctx.lez.sequencer_home().exists() || ctx.lez.storage_json().exists() {
            bail!("`just clean` failed before removing the chain data");
        }
        ctx.log("(only the Docker step of `just clean` failed; chain data and wallet storage are gone)");
    }
    ctx.send(Msg::ChainReset);
    start_sequencer(ctx).await
}

/// The genesis-funded test accounts' secrets, as `just wallet-import-test-accounts` imports them
/// (LEZ v0.4.1). The local chain and LEZ's docker devnet both fund them at genesis. Public test
/// keys: never use them on a chain that matters.
const TEST_ACCOUNT_SECRETS: [&str; 2] = [
    "10a26a9aec7d34b82364eeae45c5294dbb0a764b000b94eeb9b58511dc487c4d",
    "717940b1cc55e5d6b2066dbf1d9a3f26f212f4db08d02388177fcfedd8a9be1b",
];

/// `wallet check-health` (creates the wallet on first run), then imports the two test accounts.
/// Run through the wallet itself rather than `just wallet-import-test-accounts`, which always uses
/// LEZ's debug wallet home: a remote network has its own. Importing a key the wallet already holds
/// changes nothing, so this is safe to repeat.
pub async fn wallet_init(ctx: &mut Ctx) -> anyhow::Result<()> {
    // The wallet reads the new storage's password from `LEE_WALLET_PASSWORD`, set by `command`.
    let command = ctx.wallet(&["check-health"]);
    ctx.run_ok("wallet check-health", command).await?;
    for secret in TEST_ACCOUNT_SECRETS {
        let command = ctx.wallet(&["account", "import", "public", "--secret", secret]);
        ctx.run_ok("wallet account import public --secret <test secret>", command)
            .await?;
    }
    Ok(())
}

/// For a remote network: its sequencer answers, and reports the channel `networks.json` gives.
pub async fn check_network(ctx: &mut Ctx) -> anyhow::Result<()> {
    let Network::Remote { url, channel_id, .. } = ctx.network.clone() else {
        return Ok(());
    };
    if !ctx.rpc.healthy().await {
        bail!("no healthy sequencer at {url}");
    }
    let reported = ctx.rpc.channel_id().await;
    match (&channel_id, &reported) {
        (Some(expected), Some(reported)) if expected != reported => bail!(
            "{url} posts to channel {reported}, not the {expected} networks.json gives: another network?"
        ),
        (Some(_), None) => bail!("{url} didn't report its channel (getChannelId)"),
        _ => {}
    }
    ctx.log(format!(
        "✓ {url}: healthy, block {}, channel {}",
        ctx.rpc.last_block().await.map_or_else(|| "?".to_owned(), |b| b.to_string()),
        reported.as_deref().unwrap_or("?")
    ));
    Ok(())
}

pub async fn new_account(ctx: &mut Ctx, label: &str) -> anyhow::Result<String> {
    let mut args = vec!["account", "new", "public"];
    if !label.is_empty() {
        args.extend(["--label", label]);
    }
    let command = ctx.wallet(&args);
    let output = ctx.run_ok("wallet account new public", command).await?;
    parse_new_account(&output).ok_or_else(|| anyhow!("no account id in the wallet's output"))
}

/// The first imported account with a balance: one of the genesis test accounts.
pub async fn choose_payer(ctx: &mut Ctx) -> anyhow::Result<String> {
    let accounts = list_accounts(&ctx.lez, &ctx.password).await?;
    for account in accounts.iter().filter(|a| a.public && a.path.is_none()) {
        if ctx
            .rpc
            .account(&account.id)
            .await?
            .is_some_and(|view| view.balance() > 0)
        {
            return Ok(account.id.clone());
        }
    }
    bail!("no funded imported account in the wallet; initialise it first (key i)")
}

/// Deploys a built guest through `program_loader`, paid by `payer` (the new header and segment
/// accounts can't pay for their own claim). The header's id is the program's id. lez-programs'
/// programs (LEZ v0.4) go through `spel deploy`, like their calls; jz guests through the wallet.
pub async fn deploy(ctx: &mut Ctx, guest: &Guest, payer: &str) -> anyhow::Result<Deployment> {
    if !guest.bin.is_file() {
        bail!("{} doesn't exist; build first (key b)", guest.bin.display());
    }
    let program_id = match guest.origin {
        Origin::Program(_) => spel_deploy(ctx, guest, payer).await?,
        _ => wallet_deploy(ctx, guest, payer).await?,
    };
    ctx.log(format!("deployed {} → {program_id}", guest.name));
    let deployment = Deployment {
        name: guest.name.clone(),
        program_id,
        stale: false,
        origin: guest.origin.clone(),
    };
    ctx.send(Msg::Deployed(deployment.clone()));
    Ok(deployment)
}

/// `spel deploy`: it makes the header and segment accounts itself, saving them to the wallet
/// before uploading, and returns the program's id. `--no-save`: prog-tui keeps the id itself, so
/// spel writes no `spel.toml`.
async fn spel_deploy(ctx: &mut Ctx, guest: &Guest, payer: &str) -> anyhow::Result<String> {
    let args = [
        "deploy".to_owned(),
        guest.bin.display().to_string(),
        "--fee-payer".to_owned(),
        payer.to_owned(),
        "--no-save".to_owned(),
    ];
    let command = ctx.tool(&SPEL, &args)?;
    let output = ctx.run_ok(&format!("spel deploy {}", guest.name), command).await?;
    parse_spel_deploy(&output)
        .ok_or_else(|| anyhow!("spel didn't report deploying {}", guest.name))
}

/// The program id from `spel deploy`'s output: the `header account: <id>` it reports, confirmed
/// by the bare `<id>` it prints on stdout once the deploy lands. Its stdout and stderr arrive
/// interleaved, so their order isn't relied on.
fn parse_spel_deploy(output: &str) -> Option<String> {
    let header = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("header account:"))?
        .trim();
    (!header.is_empty() && output.lines().any(|line| line.trim() == header)).then(|| header.to_owned())
}

/// A fresh header account and one fresh segment account per chunk of the guest's code, then
/// `wallet program-loader deploy`. Returns the program's id.
async fn wallet_deploy(ctx: &mut Ctx, guest: &Guest, payer: &str) -> anyhow::Result<String> {
    let bin = guest.bin.clone();
    let name = guest.name.as_str();
    let segments = guest_bin::segment_count(&fs::read(&bin)?)
        .ok_or_else(|| anyhow!("{} isn't a risc0 program binary", bin.display()))?;
    let header = new_account(ctx, "").await?;
    let mut args = vec![
        "program-loader".to_owned(),
        "deploy".to_owned(),
        "--elf".to_owned(),
        bin.display().to_string(),
        "--header".to_owned(),
        format!("Public/{header}"),
        "--segments".to_owned(),
    ];
    for _ in 0..segments {
        args.push(format!("Public/{}", new_account(ctx, "").await?));
    }
    args.extend(["--payer".to_owned(), format!("Public/{payer}")]);
    let command = ctx.wallet(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let output = ctx
        .run_ok(&format!("wallet program-loader deploy {name}"), command)
        .await?;
    if !output.contains(&format!("Header account id: {header}")) {
        bail!("the wallet didn't report deploying {name} at {header}");
    }
    Ok(header)
}

/// One call to make, as the form gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallRequest {
    pub payer: String,
    pub program_id: String,
    /// The program's name, for reading.
    pub name: String,
    /// The guest's source, for `lez-call`.
    pub source: PathBuf,
    pub to: String,
    /// `Some(true)`: `to` signs; `Some(false)`: it never does; `None`: the dry run finds out.
    pub sign: Option<bool>,
    /// The source hints that the message is signed.
    pub hinted_signed: bool,
    pub actors: Vec<String>,
    /// Seeds to try for a new PDA, from the form.
    pub pda_seeds: Vec<String>,
    /// The source's `PdaSeed` constants.
    pub seeds: Vec<Seed>,
    /// The message's name; `None` when the program takes one message type.
    pub method: Option<String>,
    /// `name=value` for each param.
    pub values: Vec<String>,
}

/// A call ready to send: the wallet command, and what its dry run says it changes.
#[derive(Clone, Debug)]
pub struct PlannedCall {
    pub name: String,
    /// `program call …`: the words after `wallet`.
    pub wallet_args: Vec<String>,
    /// Each actor state the dry run changed, as `(account, program, after)`. Empty without a
    /// dry run.
    pub changes: Vec<(String, String, Vec<u8>)>,
    /// The PDAs the call declares, to watch: `(id, <program>/0x<seed>)`.
    pub pdas: Vec<(String, Option<String>)>,
}

/// A call on screen, ready to send once confirmed.
#[derive(Clone, Debug)]
pub enum Planned {
    /// A jz guest's: `wallet program call`, planned by `lez-dryrun`.
    Wallet(PlannedCall),
    /// A lez-programs program's: `spel send`, which simulates before it sends.
    Spel(SpelCall),
    /// L1 funds into a LEZ account: the L1 module's `channel_deposit_with_notes`.
    Bridge(crate::l1::BridgeCall),
    /// L1 funds between L1 addresses: the L1 module's `wallet_transfer_funds`.
    L1Transfer(crate::l1::TransferCall),
    /// A new `pow:` section for the L1 node's config.
    PowConfig(crate::l1::PowWrite),
}

impl Planned {
    pub fn name(&self) -> &str {
        match self {
            Self::Wallet(call) => &call.name,
            Self::Spel(call) => &call.name,
            Self::Bridge(_) => "bridge",
            Self::L1Transfer(_) => "L1 transfer",
            Self::PowConfig(_) => "L1 PoW settings",
        }
    }

    /// What Enter runs, for the plan pane's footer.
    pub fn sender(&self) -> &'static str {
        match self {
            Self::Wallet(_) => "wallet program call",
            Self::Spel(_) => "spel send",
            Self::Bridge(_) => "logosctl channel_deposit_with_notes",
            Self::L1Transfer(_) => "logosctl wallet_transfer_funds",
            Self::PowConfig(_) => "the config's pow section",
        }
    }

    /// The footer's verb for Enter.
    pub fn verb(&self) -> &'static str {
        match self {
            Self::PowConfig(_) => "write",
            _ => "send",
        }
    }
}

/// What `prepare` found: the plan's text, and the call when it can be sent.
pub struct Prepared {
    pub lines: Vec<String>,
    pub call: Option<PlannedCall>,
}

/// Encodes the message with `lez-call`, then plans the call with `lez-dryrun` against the chain:
/// its actors, signers and evidence, and what it changes. Without `lez-dryrun`, the call is sent
/// as given, with `to` signing when asked or hinted.
pub async fn prepare(ctx: &mut Ctx, request: &CallRequest) -> anyhow::Result<Prepared> {
    let accounts = list_accounts(&ctx.lez, &ctx.password).await?;
    let public: Vec<&WalletAccount> = accounts.iter().filter(|account| account.public).collect();
    let labels: Vec<String> = public
        .iter()
        .filter_map(|account| Some(format!("{}={}", account.label.as_ref()?, account.id)))
        .collect();

    // `lez-call call --print` encodes the message and gives the wallet command for the call as
    // given: what's sent when there's no dry run.
    let signs_unplanned = request.sign == Some(true)
        || (request.sign.is_none() && request.hinted_signed && !request.to.starts_with("pda:"));
    let to = if signs_unplanned && !request.to.ends_with(":sign") {
        format!("{}:sign", request.to)
    } else {
        request.to.clone()
    };
    let mut args = vec![
        "--json".to_owned(),
        "call".to_owned(),
        request.source.display().to_string(),
        "--print".to_owned(),
        "--program".to_owned(),
        request.program_id.clone(),
        "--to".to_owned(),
        to,
        "--payer".to_owned(),
        format!("Public/{}", request.payer),
    ];
    for actor in &request.actors {
        args.extend(["--actor".to_owned(), actor.clone()]);
    }
    for label in &labels {
        args.extend(["--label".to_owned(), label.clone()]);
    }
    args.extend(request.method.iter().cloned());
    args.extend(request.values.iter().cloned());
    let command = ctx.tool(&LEZ_CALL, &args)?;
    let output = ctx.run_quiet(&format!("lez-call {}", args.join(" ")), command).await?;
    let encoded = parse_json_line(&output.out, "LEZCALL").filter(|_| output.ok).ok_or_else(|| {
        let error = output.out.lines().rev().find(|line| line.starts_with("Error"));
        anyhow!("{}", error.unwrap_or("lez-call couldn't encode the message"))
    })?;
    let message_hex = encoded["message_hex"].as_str().unwrap_or_default().to_owned();
    let strings = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| Some(item.as_str()?.to_owned()))
            .collect()
    };

    if LEZ_DRYRUN.path().is_none() {
        let command = encoded["command"].as_str().unwrap_or_default().to_owned();
        let lines = vec![
            format!("message {message_hex}"),
            String::new(),
            "no dry run: lez-dryrun isn't built (key b), so this is sent as given, unchecked".to_owned(),
            String::new(),
            "same call by hand:".to_owned(),
            format!("  {command}"),
        ];
        let call = PlannedCall {
            name: request.name.clone(),
            wallet_args: strings(&encoded["wallet_args"]),
            changes: Vec::new(),
            pdas: Vec::new(),
        };
        return Ok(Prepared {
            lines,
            call: Some(call),
        });
    }

    let mut args = vec![
        "--json".to_owned(),
        "--rpc".to_owned(),
        ctx.rpc.url.clone(),
        "plan".to_owned(),
        "--payer".to_owned(),
        request.payer.clone(),
        "--program".to_owned(),
        request.program_id.clone(),
        "--program-name".to_owned(),
        request.name.clone(),
        "--message-hex".to_owned(),
        message_hex,
        "--to".to_owned(),
        request.to.clone(),
        "--budget".to_owned(),
        ctx.lez.wallet_gas_limit().to_string(),
    ];
    let mut flag = |name: &str, value: String| args.extend([name.to_owned(), value]);
    for actor in &request.actors {
        flag("--actor", actor.clone());
    }
    for account in &public {
        flag("--signer", account.id.clone());
    }
    for label in &labels {
        flag("--label", label.clone());
    }
    for seed in &request.seeds {
        flag("--seed", format!("{}={}", seed.name, seed.bytes));
    }
    for seed in &request.pda_seeds {
        flag("--seed", seed.clone());
    }
    for mentioned in strings(&encoded["mentioned"]) {
        flag("--mention", mentioned);
    }
    match request.sign {
        Some(true) => args.push("--sign".to_owned()),
        Some(false) => args.push("--no-sign".to_owned()),
        None => {}
    }
    if request.hinted_signed {
        args.push("--hinted-signed".to_owned());
    }
    let command = ctx.tool(&LEZ_DRYRUN, &args)?;
    let output = ctx.run_quiet(&format!("lez-dryrun {}", args.join(" ")), command).await?;
    let Some(result) = parse_json_line(&output.out, "LEZDRYRUN") else {
        let error = output.out.lines().rev().find(|line| line.starts_with("Error"));
        bail!("{}", error.unwrap_or("lez-dryrun printed no plan"));
    };
    let plan = &result["plan"];
    let mut lines = strings(&result["lines"]);
    if lines.is_empty() {
        // A lez-dryrun built before its JSON carried the text: say so, rather than show nothing.
        lines = vec![
            "lez-dryrun printed no plan text: rebuild it (key b)".to_owned(),
            String::new(),
            plan["error"].as_str().map_or_else(
                || "the dry run worked".to_owned(),
                |error| format!("✗ {error}"),
            ),
            String::new(),
            "same call by hand:".to_owned(),
            format!("  {}", plan["command"].as_str().unwrap_or_default()),
        ];
    }
    if plan["ok"] != true {
        return Ok(Prepared { lines, call: None });
    }
    let changes = plan["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| {
            Some((
                change["account"].as_str()?.to_owned(),
                change["program"].as_str()?.to_owned(),
                unhex(change["after"].as_str()?)?,
            ))
        })
        .collect();
    let pdas = plan["actors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|actor| actor["admission"] == "pda")
        .filter_map(|actor| {
            let pda = actor["pda"].as_str().map(str::to_owned);
            Some((actor["account"].as_str()?.to_owned(), pda))
        })
        .collect();
    let wallet_args = strings(&plan["wallet_args"]);
    lines.push(String::new());
    lines.extend(wallet_dry_run(ctx, &wallet_args).await);
    let call = PlannedCall {
        name: request.name.clone(),
        wallet_args,
        changes,
        pdas,
    };
    Ok(Prepared {
        lines,
        call: Some(call),
    })
}

/// The wallet's own `--dry-run` of `wallet_args`: the fee at the head of the chain, and whether
/// the transaction as built (signed, with nonces and the fee declared) would apply or revert.
/// `lez-dryrun` plans what the call needs but involves no fee, so this is the price check. It
/// never blocks the call: a revert is shown for the user to weigh.
async fn wallet_dry_run(ctx: &mut Ctx, wallet_args: &[String]) -> Vec<String> {
    let mut args = vec!["--dry-run"];
    args.extend(wallet_args.iter().map(String::as_str));
    let command = ctx.wallet(&args);
    let output = match ctx.run_quiet("wallet --dry-run program call", command).await {
        Ok(output) => output,
        Err(error) => return vec![format!("wallet --dry-run didn't run: {error}")],
    };
    let report = dry_run_report(&output.out);
    if report.is_empty() {
        let error = output.out.lines().rev().find(|line| line.starts_with("Error"));
        return vec![format!(
            "wallet --dry-run gave no report: {}",
            error.unwrap_or("rebuild the wallet (key b)")
        )];
    }
    let mut lines = vec!["wallet --dry-run (the transaction as it would be sent):".to_owned()];
    lines.extend(report.iter().map(|line| format!("  {}", line.trim_end())));
    if report.iter().any(|line| line.contains("action REVERTS")) {
        lines.push("⚠ it would revert: its fee is still charged".to_owned());
    }
    lines
}

/// The lines of the wallet's `Dry run: …` report, without the rest of its output.
fn dry_run_report(output: &str) -> Vec<&str> {
    let mut lines = output.lines().skip_while(|line| !line.starts_with("Dry run:"));
    lines.next();
    lines.take_while(|line| line.starts_with("  ")).collect()
}

/// Plans `request`; the plan goes to the UI, to confirm before [`call`] sends it.
pub async fn plan(ctx: &mut Ctx, title: String, request: CallRequest) -> anyhow::Result<()> {
    let prepared = prepare(ctx, &request).await?;
    let ok = prepared.call.is_some();
    ctx.send(Msg::Plan {
        title,
        lines: prepared.lines,
        call: prepared.call.map(Planned::Wallet),
    });
    if !ok {
        bail!("nothing to send: see the plan");
    }
    Ok(())
}

/// Plans a lez-programs program's call with `spel send --dry-run`: the actors it declares and
/// why, the signers, and the encoded message. The plan goes to the UI, to confirm before
/// [`spel_call`] sends it.
pub async fn spel_plan(ctx: &mut Ctx, title: String, call: SpelCall) -> anyhow::Result<()> {
    let accounts = list_accounts(&ctx.lez, &ctx.password).await?;
    let labels = accounts
        .iter()
        .filter(|account| account.public)
        .filter_map(|account| Some((account.label.clone()?, account.id.clone())))
        .collect();
    let call = spel::resolve_shorthands(&call, &labels).map_err(|error| anyhow!(error))?;
    let args = call.args(true);
    let command = ctx.tool(&SPEL, &args)?;
    let output = ctx.run_quiet(&format!("spel {}", args.join(" ")), command).await?;
    let mut lines: Vec<String> = output
        .out
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect();
    lines.push(String::new());
    lines.push(
        "Enter sends it: spel simulates first and doesn't send a call that would be refused.".to_owned(),
    );
    lines.push(String::new());
    lines.push("same call by hand (source env.sh first):".to_owned());
    lines.push(format!("  {}", call.command_line()));
    let ok = output.ok;
    ctx.send(Msg::Plan {
        title,
        lines,
        call: ok.then_some(Planned::Spel(call)),
    });
    if !ok {
        bail!("spel couldn't plan the call: see the plan");
    }
    Ok(())
}

/// What the wallet (and spel, through it) prints when it stops waiting for a sent transaction.
const NOT_FOUND_IN_BLOCKS: &str = "Transaction not found in preconfigured amount of blocks";

/// How long to keep asking for a receipt after the wallet stopped waiting.
const LATE_RECEIPT_WAIT: Duration = Duration::from_mins(10);

/// The hash of a transaction the wallet sent but stopped waiting for: `output` says it wasn't
/// found within the blocks the wallet waits (`seq_tx_poll_max_blocks`), and names a 64-hex hash
/// (`Submitted <hash>`, `Transaction hash is <hash>`, `❌ <hash> was not included`). The last one
/// named, so a deploy's last transaction rather than its first.
pub fn timed_out_tx(output: &str) -> Option<String> {
    if !output.contains(NOT_FOUND_IN_BLOCKS) {
        return None;
    }
    output
        .split(|c: char| !c.is_ascii_hexdigit())
        .filter(|word| word.len() == 64)
        .last()
        .map(str::to_ascii_lowercase)
}

/// When the wallet stopped waiting, asks the sequencer for the transaction's receipt until it
/// shows or [`LATE_RECEIPT_WAIT`] passes. On a slow chain a transaction can land after the
/// wallet gave up: that's not a failure. `None` when `output` isn't that case.
async fn late_receipt(ctx: &mut Ctx, output: &str) -> Option<anyhow::Result<Option<Receipt>>> {
    let hash = timed_out_tx(output)?;
    ctx.log(format!(
        "the wallet stopped waiting for {}…; asking the sequencer for its receipt (up to {} min)",
        &hash[..8],
        LATE_RECEIPT_WAIT.as_secs() / 60
    ));
    let deadline = Instant::now() + LATE_RECEIPT_WAIT;
    loop {
        match ctx.rpc.receipt(&hash).await {
            Ok(Some(receipt)) => return Some(Ok(Some(receipt))),
            Ok(None) if Instant::now() < deadline => {}
            Ok(None) => {
                ctx.log(format!(
                    "{hash} is still not in a block; it may yet land (getTransactionReceipt)"
                ));
                return Some(Ok(None));
            }
            Err(error) => return Some(Err(error)),
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Logs a late receipt and turns it into the call's outcome: `Ok` when it applied.
fn late_outcome(ctx: &mut Ctx, what: &str, receipt: anyhow::Result<Option<Receipt>>) -> anyhow::Result<()> {
    match receipt? {
        Some(Receipt { success: true, fee }) => {
            ctx.log(format!("✓ {what} landed late, in a block: applied (fee {fee})"));
            Ok(())
        }
        Some(Receipt { success: false, fee }) => {
            ctx.log(format!("✗ {what} landed late, in a block, but reverted (fee {fee} charged)"));
            bail!("{what} reverted")
        }
        None => bail!("{what} wasn't in a block within the wait; it may still land"),
    }
}

/// Sends a lez-programs program's call with `spel send`. spel simulates it first and sends
/// nothing that would be refused; once it's included, it prints each declared actor that changed.
pub async fn spel_call(ctx: &mut Ctx, call: &SpelCall) -> anyhow::Result<()> {
    let log_offset = sequencer::log_len(&ctx.state_dir);
    let managed = sequencer::managed_pgid(&ctx.state_dir).is_some();
    let args = call.args(false);
    let command = ctx.tool(&SPEL, &args)?;
    let output = ctx
        .run(&format!("spel send {} ({})", spel::kebab(&call.message), call.name), command)
        .await?;
    if output.ok {
        return Ok(());
    }
    // spel stopped waiting, but the call may have landed since.
    if let Some(receipt) = late_receipt(ctx, &output.out).await {
        return late_outcome(ctx, &format!("the call to {}", call.name), receipt);
    }
    // spel exits with EXIT_NO_CHANGE for a refusal in simulation (nothing sent) and for an
    // included call that changed nothing; anything else is a failure to send.
    if output.code != Some(spel::EXIT_NO_CHANGE) {
        bail!("spel send failed");
    }
    if output.out.contains("Refused in simulation") {
        bail!("refused in simulation, so nothing was sent");
    }
    report_revert(ctx, log_offset, managed).await;
    bail!("included, but nothing changed: a no-op, or a refusal the simulation didn't foresee")
}

/// `spel inspect <account>` decoded through `idl`: the account's actor state under `program`.
pub async fn spel_inspect(
    ctx: &mut Ctx,
    idl: &Path,
    program: &str,
    account: &str,
) -> anyhow::Result<String> {
    let args = vec![
        "--idl".to_owned(),
        idl.display().to_string(),
        "--program".to_owned(),
        program.to_owned(),
        "inspect".to_owned(),
        account.to_owned(),
    ];
    let command = ctx.tool(&SPEL, &args)?;
    ctx.run_ok(&format!("spel inspect {}", short(account)), command)
        .await
}

/// Sends a planned call with `wallet program call`, then checks each state its dry run said it
/// changes against the chain. Watches the PDAs it declared, as `PDA of <name>`. On a revert,
/// shows why, from the sequencer's log.
pub async fn call(ctx: &mut Ctx, call: &PlannedCall) -> anyhow::Result<()> {
    let log_offset = sequencer::log_len(&ctx.state_dir);
    let managed = sequencer::managed_pgid(&ctx.state_dir).is_some();
    let command = ctx.wallet(&call.wallet_args.iter().map(String::as_str).collect::<Vec<_>>());
    let label = format!("wallet program call ({})", call.name);
    let output = ctx.run(&label, command).await?;
    if !output.ok {
        // The wallet stopped waiting, but the call may have landed since.
        match late_receipt(ctx, &output.out).await {
            Some(receipt) => late_outcome(ctx, &format!("the call to {}", call.name), receipt)?,
            None => bail!("`{label}` failed"),
        }
    }
    for (id, pda) in &call.pdas {
        ctx.send(Msg::Watch(id.clone(), format!("PDA of {}", call.name), pda.clone()));
    }
    if call.changes.is_empty() {
        ctx.log("no dry run said what this changes, so there's nothing to check");
        return Ok(());
    }
    let mut matched = true;
    for (account, program, after) in &call.changes {
        let actual = ctx
            .rpc
            .account(account)
            .await?
            .and_then(|view| view.actor_states.get(program).cloned())
            .unwrap_or_default();
        let ok = actual == *after;
        matched &= ok;
        ctx.log(format!(
            "{} {}@{}: now {}{}",
            if ok { "✓" } else { "✗" },
            short(account),
            short(program),
            describe_bytes(&actual),
            if ok {
                " (as the dry run said)".to_owned()
            } else {
                format!(": expected {}", describe_bytes(after))
            }
        ));
    }
    if !matched {
        report_revert(ctx, log_offset, managed).await;
        bail!("the chain doesn't match the dry run: the call probably reverted");
    }
    Ok(())
}

/// Logs why a transaction reverted: the sequencer log lines written since `log_offset`. Only a
/// sequencer prog-tui started writes to a log it can read.
async fn report_revert(ctx: &mut Ctx, log_offset: u64, managed: bool) {
    if !managed {
        ctx.log("the revert reason is in the external sequencer's own log");
        return;
    }
    // Give the sequencer a moment to flush the block's log lines.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = sequencer::read_log_from(&ctx.state_dir, log_offset, 256 * 1024);
    let reasons = sequencer::revert_reasons(&log);
    if reasons.is_empty() {
        ctx.log("no revert reason found in the sequencer log");
    }
    for reason in reasons {
        ctx.log(format!("sequencer: {reason}"));
    }
}

// ---- Native token transfers ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOutcome {
    /// The recipient got `amount`; the sender also paid `fee`.
    Moved { fee: u128 },
    /// Included and charged, but nothing was credited.
    Reverted { fee: u128 },
    /// Neither balance changed.
    Unchanged,
}

/// What a transfer did, judged from both balances before and after. The wallet says "included in
/// block" even when a transfer reverts, so this is the only way to tell.
pub fn transfer_outcome(
    sender: (u128, u128),
    recipient: (u128, u128),
    amount: u128,
) -> TransferOutcome {
    let (sender_before, sender_after) = sender;
    let (recipient_before, recipient_after) = recipient;
    let spent = sender_before.saturating_sub(sender_after);
    if recipient_after == recipient_before.saturating_add(amount) {
        TransferOutcome::Moved {
            fee: spent.saturating_sub(amount),
        }
    } else if spent > 0 {
        TransferOutcome::Reverted { fee: spent }
    } else {
        TransferOutcome::Unchanged
    }
}

/// A native transfer's serialized size, rounded up: 511 bytes measured, 544 when it also admits a
/// new recipient.
const TRANSFER_BYTES_ESTIMATE: u128 = 600;

/// The fee reserve the sequencer checks the payer for at submission (`fee_reserve` in
/// `lez/programs/fee/core/src/assess.rs`): `gas_limit·base_fee_exec + bytes·base_fee_stor + tip`,
/// with the wallet's tip of 0 and the byte count estimated.
pub fn fee_reserve_estimate(gas_limit: u64, base_fee_exec: u64, base_fee_stor: u64) -> u128 {
    u128::from(gas_limit) * u128::from(base_fee_exec)
        + TRANSFER_BYTES_ESTIMATE * u128::from(base_fee_stor)
}

async fn balance(rpc: &Rpc, id: &str) -> anyhow::Result<Option<u128>> {
    Ok(rpc.account(id).await?.map(|view| view.balance()))
}

/// Sends `amount` of the native token with `wallet auth-transfer send`, then checks both balances.
/// A recipient given by its initial key goes out with `--to-initial-key`, so it needn't be on
/// chain or in the wallet.
pub async fn transfer(ctx: &mut Ctx, from: &str, to: &Recipient, amount: u128) -> anyhow::Result<()> {
    let by_key = matches!(to, Recipient::Key { .. });
    let to_arg = match to {
        Recipient::Id(id) => ["--to".to_owned(), format!("Public/{id}")],
        Recipient::Key { key, .. } => ["--to-initial-key".to_owned(), key.clone()],
    };
    let to = to.id();
    if from == to {
        bail!("from and to are the same account");
    }
    let accounts = list_accounts(&ctx.lez, &ctx.password).await?;
    let in_wallet = |id: &str| accounts.iter().any(|a| a.public && a.id == id);
    if !in_wallet(from) {
        bail!("{} isn't a public account in this wallet, so it can't sign", short(from));
    }
    let sender_before = balance(&ctx.rpc, from).await?.unwrap_or(0);
    // The sender pays the fee, and the sequencer rejects a transaction whose payer can't cover
    // the fee reserve ("Incorrect fee"). The reserve is held before execution, so the amount
    // has to come on top of it.
    let (base_fee_exec, base_fee_stor) = ctx
        .rpc
        .base_fees()
        .await
        .ok_or_else(|| anyhow!("couldn't read the fee state (getFeeState)"))?;
    let reserve = fee_reserve_estimate(ctx.lez.wallet_gas_limit(), base_fee_exec, base_fee_stor);
    if sender_before < amount.saturating_add(reserve) {
        bail!(
            "{} holds {sender_before}; sending {amount} needs about {} ({amount} plus ~{reserve} \
             held for the fee, which the sender pays). Fund it first, e.g. from PAYER",
            short(from),
            amount.saturating_add(reserve)
        );
    }
    let recipient_before = balance(&ctx.rpc, to).await?;
    if recipient_before.is_none() && !in_wallet(to) && !by_key {
        // The engine only runs an actor on an account that is on chain, signs, or comes with
        // evidence; the wallet can only give evidence for accounts it holds keys for, or whose
        // initial key it's given.
        bail!(
            "{} isn't on chain and isn't in this wallet: an unused account needs its initial key \
             (enter the 66-hex initial key as `to`)",
            short(to)
        );
    }
    let recipient_before = recipient_before.unwrap_or(0);

    let log_offset = sequencer::log_len(&ctx.state_dir);
    let managed = sequencer::managed_pgid(&ctx.state_dir).is_some();
    let amount_text = amount.to_string();
    let command = ctx.wallet(&[
        "auth-transfer",
        "send",
        "--from",
        &format!("Public/{from}"),
        &to_arg[0],
        &to_arg[1],
        "--amount",
        &amount_text,
    ]);
    let via = if by_key { " (by initial key)" } else { "" };
    let label = format!("wallet auth-transfer send {amount} {} → {}{via}", short(from), short(to));
    let output = ctx.run(&label, command).await?;
    if !output.ok {
        // The wallet stopped waiting, but the transfer may have landed since: then the
        // balances below say what it did.
        match late_receipt(ctx, &output.out).await {
            Some(receipt) => late_outcome(ctx, "the transfer", receipt)?,
            None => bail!("`{label}` failed"),
        }
    }

    // The credit is an async message: give it up to a minute to land.
    let deadline = Instant::now() + Duration::from_mins(1);
    let (sender_after, recipient_after) = loop {
        let sender_after = balance(&ctx.rpc, from).await?.unwrap_or(0);
        let recipient_after = balance(&ctx.rpc, to).await?.unwrap_or(0);
        if recipient_after != recipient_before || Instant::now() > deadline {
            break (sender_after, recipient_after);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    match transfer_outcome(
        (sender_before, sender_after),
        (recipient_before, recipient_after),
        amount,
    ) {
        TransferOutcome::Moved { fee } => {
            ctx.log(format!(
                "✓ moved {amount} from {} to {} (fee {fee}); {} now holds {recipient_after}",
                short(from),
                short(to),
                short(to)
            ));
            Ok(())
        }
        TransferOutcome::Reverted { fee } => {
            ctx.log(format!("✗ reverted: nothing credited, fee {fee} charged"));
            report_revert(ctx, log_offset, managed).await;
            bail!("the transfer reverted")
        }
        TransferOutcome::Unchanged => bail!("neither balance changed within a minute"),
    }
}

/// A transfer's recipient: an account id, or a public account's initial key (33 bytes of hex, as
/// `wallet account get --keys` prints it after `initial key`). Only the key lets an unused account
/// outside this wallet receive: the wallet sends it with `--to-initial-key`, as the evidence that
/// names the account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recipient {
    Id(String),
    Key { key: String, id: String },
}

impl Recipient {
    /// 66 hex characters (optionally `0x`) of a Schnorr initial key are a key; anything else is an
    /// account id. The two can't be confused: base58 of 32 bytes is at most 44 characters.
    pub fn parse(text: &str) -> Self {
        let text = text.trim();
        let hex = text.strip_prefix("0x").unwrap_or(text).to_ascii_lowercase();
        let key = crate::rpc::unhex(&hex).and_then(|bytes| <[u8; 33]>::try_from(bytes).ok());
        match key.and_then(|key| public_account_id(&key)) {
            Some(id) => Self::Key { id, key: hex },
            None => Self::Id(bare_account_id(text).to_owned()),
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) | Self::Key { id, .. } => id,
        }
    }
}

/// `AccountId::for_initial_key` (`lee/state_machine/core/src/account.rs`) for a borsh
/// `SigningKeyState` (a key-type byte, then the 32-byte key commitment):
/// `SHA-256(PUBLIC_PREFIX ‖ SHA-256(SCHNORR_PREFIX ‖ commitment))`, as base58. `None` for a key type
/// other than Schnorr (0), the only one an account starts with.
pub fn public_account_id(initial_key: &[u8; 33]) -> Option<String> {
    use sha2::{Digest as _, Sha256};
    const PUBLIC_PREFIX: &[u8; 32] = b"/LEE/v0.3/AccountId/Public/\x00\x00\x00\x00\x00";
    const SCHNORR_PREFIX: &[u8; 32] = b"/LEE/v0.3/AccountId/Public/Schn/";
    let (key_type, commitment) = initial_key.split_first()?;
    if *key_type != 0 {
        return None;
    }
    let key_hash = Sha256::new().chain_update(SCHNORR_PREFIX).chain_update(commitment).finalize();
    let id = Sha256::new().chain_update(PUBLIC_PREFIX).chain_update(key_hash).finalize();
    Some(bs58::encode(id).into_string())
}

/// An account id as typed: trimmed, with an optional `Public/` prefix removed.
pub fn bare_account_id(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("Public/").unwrap_or(text)
}

/// A positive whole amount.
pub fn parse_amount(text: &str) -> Option<u128> {
    text.trim().parse().ok().filter(|amount| *amount > 0)
}

pub fn short(id: &str) -> String {
    if id.len() > 8 {
        format!("{}…", &id[..8])
    } else {
        id.to_owned()
    }
}

// ---- The walkthrough ----

/// The walkthrough's steps. On a remote network the second step checks the network instead of
/// resetting a chain, which isn't prog-tui's to reset.
pub fn walkthrough_steps(network: &Network) -> [&'static str; 6] {
    [
        "Build wallet, lez-programs, jz guests, tools",
        if network.is_local() {
            "Reset the chain, start the sequencer"
        } else {
            "Check the sequencer and its channel"
        },
        "Initialise wallet, import test accounts",
        "Set PAYER, create ACCOUNT",
        "Deploy token",
        "Create a token: 1000 to ACCOUNT, check it",
    ]
}

/// The walkthrough's token supply, all minted to `ACCOUNT`.
const WALKTHROUGH_SUPPLY: u128 = 1000;

macro_rules! step {
    ($ctx:expr, $index:expr, $body:expr) => {{
        $ctx.send(Msg::Step($index, StepState::Running));
        match $body {
            Ok(value) => {
                $ctx.send(Msg::Step($index, StepState::Done));
                value
            }
            Err(error) => {
                $ctx.send(Msg::Step($index, StepState::Failed));
                return Err(error);
            }
        }
    }};
}

/// WALKTHROUGH.md, from a clean chain: lez-programs' token program, deployed (`spel deploy`) and
/// called (`spel send`) with spel.
pub async fn walkthrough(ctx: &mut Ctx, stop: Option<StopTarget>) -> anyhow::Result<()> {
    ctx.send(Msg::Checklist(
        walkthrough_steps(&ctx.network).iter().map(|step| (*step).to_owned()).collect(),
    ));
    // A remote wallet keeps its accounts between runs, so a second run would trip over labels the
    // first one made: there, new accounts get none.
    let label = |label: &'static str| if ctx.network.is_local() { label } else { "" };
    let (account_label, token_label) = (label("account"), label("jz-token"));
    step!(ctx, 0, build(ctx).await);
    if ctx.network.is_local() {
        step!(ctx, 1, reset(ctx, stop).await);
    } else {
        step!(ctx, 1, check_network(ctx).await);
    }
    step!(ctx, 2, wallet_init(ctx).await);
    let (payer, account) = step!(ctx, 3, async {
        let payer = choose_payer(ctx).await?;
        ctx.send(Msg::SetPayer(payer.clone()));
        let account = new_account(ctx, account_label).await?;
        ctx.send(Msg::SetAccount(account.clone()));
        ctx.log(format!("PAYER={payer} ACCOUNT={account}"));
        anyhow::Ok((payer, account))
    }
    .await);
    let deployment = step!(ctx, 4, async {
        let guest = ctx
            .programs
            .guests()
            .into_iter()
            .find(|guest| guest.origin == Origin::Program("token".to_owned()))
            .ok_or_else(|| anyhow!("lez-programs has no token program"))?;
        deploy(ctx, &guest, &payer).await
    }
    .await);
    step!(ctx, 5, async {
        // A token's definition lives on an account of its own, which signs for it; the initial
        // supply goes to ACCOUNT's holding, which signs too.
        let definition = new_account(ctx, token_label).await?;
        let idl = ctx.programs.idl("token");
        let call = SpelCall {
            name: deployment.name.clone(),
            idl: idl.clone(),
            program_id: deployment.program_id.clone(),
            payer: payer.clone(),
            message: "NewDefinition".to_owned(),
            root: definition.clone(),
            signers: vec![definition.clone(), account.clone()],
            actors: Vec::new(),
            fields: vec![
                ("name".to_owned(), "JZ".to_owned()),
                ("total_supply".to_owned(), WALKTHROUGH_SUPPLY.to_string()),
                ("mint_authority".to_owned(), "none".to_owned()),
                ("holding".to_owned(), account.clone()),
            ],
        };
        ctx.log(format!("$ {}", call.command_line()));
        spel_call(ctx, &call).await?;
        let holding = spel_inspect(ctx, &idl, &deployment.program_id, &account).await?;
        if !spel::shows_holding(&holding, WALKTHROUGH_SUPPLY) {
            bail!("expected ACCOUNT to hold {WALKTHROUGH_SUPPLY} JZ, found: {}", holding.trim());
        }
        ctx.log(format!("✓ ACCOUNT holds {WALKTHROUGH_SUPPLY} JZ"));
        anyhow::Ok(())
    }
    .await);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_spel_inspect_output() {
        let json = "{\n  \"greetings\": \"test1\"\n}\n";
        assert_eq!(parse_inspect(json).as_deref(), Some("{\"greetings\":\"test1\"}"));
        let with_header = format!("(acc, prog): 9 bytes\n{json}");
        assert_eq!(parse_inspect(&with_header).as_deref(), Some("{\"greetings\":\"test1\"}"));
        assert_eq!(parse_inspect("nothing"), None);
    }

    #[test]
    fn reads_spel_deploy_output() {
        let id = "B6Es5QgFbbB47PLmrBW7qnFzATpXeRrBG2P3XdKQs86C";
        // stdout's bare id can arrive before stderr's last lines.
        let output = format!(
            "📦 Deploying token.bin (300000 bytes, 4 segments), fee payer 6iArKUXx\n   header account: {id}\n\
             Transaction hash is 1f2e\n{id}\n✅ Program deployed. Address it with --program {id},\n"
        );
        assert_eq!(parse_spel_deploy(&output).as_deref(), Some(id));
        let unconfirmed = format!("   header account: {id}\n❌ Deploy failed: Timeout\n");
        assert_eq!(parse_spel_deploy(&unconfirmed), None);
        let mismatched = format!("   header account: {id}\nSomeOtherId\n");
        assert_eq!(parse_spel_deploy(&mismatched), None);
        assert_eq!(parse_spel_deploy("nothing"), None);
    }

    #[test]
    fn classifies_transfer_outcomes() {
        // The values from a real transfer of 1000: the sender lost 5088.
        assert_eq!(
            transfer_outcome((19_999_986_297_496, 19_999_986_292_408), (0, 1000), 1000),
            TransferOutcome::Moved { fee: 4088 }
        );
        assert_eq!(
            transfer_outcome((10_000, 5_912), (7, 7), 1000),
            TransferOutcome::Reverted { fee: 4088 }
        );
        assert_eq!(
            transfer_outcome((10_000, 10_000), (7, 7), 1000),
            TransferOutcome::Unchanged
        );
    }

    #[test]
    fn estimates_the_fee_reserve() {
        // The dev chain's opening state: both base fees 8, the wallet's default gas limit.
        assert_eq!(fee_reserve_estimate(2_000_000, 8, 8), 16_004_800);
        assert_eq!(fee_reserve_estimate(0, 8, 8), 4_800);
    }

    #[test]
    fn parses_transfer_inputs() {
        assert_eq!(bare_account_id(" Public/2RHZ "), "2RHZ");
        assert_eq!(bare_account_id("2RHZ"), "2RHZ");
        assert_eq!(parse_amount("1000"), Some(1000));
        assert_eq!(parse_amount(" 7 "), Some(7));
        assert_eq!(parse_amount("0"), None);
        assert_eq!(parse_amount("-5"), None);
        assert_eq!(parse_amount("ten"), None);
    }

    #[test]
    fn finds_the_transaction_the_wallet_stopped_waiting_for() {
        // spel send on the public testnet, 2026-12-02.
        let spel = "Fee payer: jz-test (BRuF2FQCYEpuJPNjLhRK1p43uK5HunbvRShkpuZzNfYS)\n\
            Submitted 06b02d7fd90429fc29e7a1bbce5bf6255c0a0557de76408c4523cac4df69e4aa, waiting for a block...\n\
            \u{274c} 06b02d7fd90429fc29e7a1bbce5bf6255c0a0557de76408c4523cac4df69e4aa was not included: \
            Transaction not found in preconfigured amount of blocks\n";
        assert_eq!(
            timed_out_tx(spel).as_deref(),
            Some("06b02d7fd90429fc29e7a1bbce5bf6255c0a0557de76408c4523cac4df69e4aa")
        );
        // A deploy: the last hash named is the one that timed out.
        let deploy = "Transaction hash is BCBE423A6499B568392ACFB0554F243495D9A48F8C059E9861FCE74A8B29CB79\n\
            Transaction hash is 1111111111111111111111111111111111111111111111111111111111111111\n\
            Error: segment 1 transaction did not finalize\nCaused by:\n    \
            Transaction not found in preconfigured amount of blocks\n";
        assert_eq!(timed_out_tx(deploy).as_deref(), Some(&"1".repeat(64)[..]));
        // Any other failure isn't this case, and an account id isn't a hash.
        assert_eq!(timed_out_tx("Refused in simulation, so not sent: no"), None);
        assert_eq!(timed_out_tx(&format!("{NOT_FOUND_IN_BLOCKS}: Public/BRuF2FQC")), None);
    }

    #[test]
    fn parses_a_recipient_by_key() {
        // lee_core's `an_initial_key_gives_its_account_id`: Schnorr, commitment [7; 32].
        let initial = format!("00{}", "07".repeat(32));
        let id = "N2k68narJVM21VGmt8V6nM5o9E38ASXxAwvLZzt7XjE";
        let key = Recipient::Key { key: initial.clone(), id: id.to_owned() };
        assert_eq!(Recipient::parse(&initial), key);
        assert_eq!(Recipient::parse(&format!(" 0x{} ", initial.to_ascii_uppercase())), key);
        assert_eq!(Recipient::parse(&format!("Public/{id}")), Recipient::Id(id.to_owned()));
        // 32 bytes (the old pk) and an unknown key type aren't initial keys.
        assert_eq!(Recipient::parse(&initial[2..]), Recipient::Id(initial[2..].to_owned()));
        let other = format!("01{}", "07".repeat(32));
        assert_eq!(Recipient::parse(&other), Recipient::Id(other.clone()));
    }

    #[test]
    fn dry_run_report_is_the_wallets_indented_lines() {
        let output = "noise\nDry run: nothing sent\n  fee payer:        A\n  action:           applies\nlater\n";
        assert_eq!(
            dry_run_report(output),
            ["  fee payer:        A", "  action:           applies"]
        );
        assert!(dry_run_report("Error: no").is_empty());
    }
}

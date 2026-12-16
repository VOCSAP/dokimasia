//! Child process driven by the integration tests: argv echo, process trees, a fake scratch
//! provider, and a fake `gh` when copied under that name. Not part of the shipped binary.
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn record(pidfile: &Path) {
    let pid = std::process::id();
    let created = dokimasia::state::process_created(pid).unwrap_or(0);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(pidfile)
        .expect("pidfile");
    file.write_all(format!("{pid} {created}\n").as_bytes())
        .expect("pidfile write");
}

fn lines(pidfile: &Path) -> usize {
    fs::read_to_string(pidfile)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn unique(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{}-{nanos:x}", std::process::id())
}

/// Runs each `then`-separated command of this probe through the runner, and prints what this
/// process has measured before the first and after the last. `keep <mib> <cpu_ms>` is not
/// launched: this process commits and burns that much itself.
fn measure(commands: &[String]) {
    fn report() {
        match dokimasia::resources::snapshot() {
            Ok(cost) => println!(
                "SNAPSHOT {} {} {}",
                cost.peak_memory_bytes,
                cost.cpu_user.as_micros(),
                cost.cpu_kernel.as_micros()
            ),
            Err(reason) => println!("UNMEASURED {reason}"),
        }
    }
    report();
    let mut kept = Vec::new();
    for command in commands.split(|arg| arg == "then") {
        if command[0] == "keep" {
            kept.push(commit(command[1].parse().expect("MiB")));
            burn(Duration::from_millis(command[2].parse().expect("CPU ms")));
            continue;
        }
        let mut argv = vec![env::current_exe().expect("exe").into_os_string()];
        argv.extend(command.iter().map(Into::into));
        let spec = dokimasia::runner::Spec {
            argv,
            cwd: env::current_dir().expect("cwd"),
            env: dokimasia::runner::EnvPolicy {
                inherit: true,
                ..Default::default()
            },
            timeout: Some(Duration::from_secs(60)),
            output: dokimasia::runner::Output::Capture { limit: 4096 },
        };
        let run = dokimasia::runner::run(&spec, &dokimasia::runner::Cancel::new());
        assert_eq!(
            run.outcome,
            dokimasia::runner::Outcome::Exited { code: 0 },
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        std::io::stdout().write_all(&run.stdout).expect("stdout");
    }
    report();
}

/// Commits `mib` MiB, burns CPU until this process has used `cpu_ms` of it, then runs
/// `child` as a probe of its own while still holding the memory.
fn hold(mib: usize, cpu_ms: u64, child: &[String]) {
    let held = commit(mib);
    burn(Duration::from_millis(cpu_ms));
    if !child.is_empty() {
        let status = Command::new(env::current_exe().expect("exe"))
            .args(child)
            .status()
            .expect("child");
        assert!(status.success(), "child {child:?}: {status}");
    }
    std::hint::black_box(&held);
}

fn grow(mib: usize, chunk_mib: usize) {
    let mut held = Vec::new();
    while held.len() * chunk_mib < mib {
        held.push(commit(chunk_mib));
    }
    std::hint::black_box(&held);
}

/// Left untouched on purpose: committed memory counts whether or not it is resident.
fn commit(mib: usize) -> Vec<u8> {
    std::hint::black_box(vec![0u8; mib << 20])
}

fn burn(cpu: Duration) {
    #[cfg(windows)]
    while cpu_time() < cpu {
        for i in 0..100_000u32 {
            std::hint::black_box(i);
        }
    }
    #[cfg(not(windows))]
    let _ = cpu;
}

#[cfg(windows)]
fn cpu_time() -> Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    // SAFETY: an all-zero FILETIME is a valid value.
    let mut times: [FILETIME; 4] = unsafe { std::mem::zeroed() };
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: the pseudo handle names this process and the four outputs are distinct.
    let read = unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) };
    assert_ne!(read, 0, "GetProcessTimes");
    let ticks =
        |time: &FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

/// Raises `mine` and waits for `theirs`, so that two probes are alive at the same time.
fn meet(mine: &Path, theirs: &Path) {
    fs::write(mine, "").expect("flag");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !theirs.exists() {
        assert!(Instant::now() < deadline, "no {}", theirs.display());
        sleep(Duration::from_millis(10));
    }
}

/// Runs `args` as a probe of its own and ends with its exit code.
fn then(args: &[String]) -> ! {
    let status = Command::new(env::current_exe().expect("exe"))
        .args(args)
        .status()
        .expect("child");
    std::process::exit(status.code().unwrap_or(1))
}

fn wait_for_lines(file: &Path, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while lines(file) < count {
        assert!(
            Instant::now() < deadline,
            "{count} lines of {}",
            file.display()
        );
        sleep(Duration::from_millis(10));
    }
}

/// Waits for the first process of `pidfile` to have ended, then long enough for whoever
/// waited on it to have acted.
fn outlast(pidfile: &Path) {
    wait_for_lines(pidfile, 1);
    let text = fs::read_to_string(pidfile).expect("pidfile");
    let mut first = text.split_whitespace();
    let mut next = || first.next().expect("pid and creation").parse::<u64>();
    let (pid, created) = (next().expect("pid") as u32, next().expect("creation"));
    let deadline = Instant::now() + Duration::from_secs(30);
    while dokimasia::state::process_alive(pid, Some(created)) {
        assert!(Instant::now() < deadline, "{pid} never ended");
        sleep(Duration::from_millis(10));
    }
    sleep(Duration::from_millis(500));
}

/// Never returns in time: records this process and a child of it, then sleeps.
fn hang(pidfile: &Path) {
    record(pidfile);
    #[allow(
        clippy::zombie_processes,
        reason = "the leaf must outlive this process"
    )]
    Command::new(env::current_exe().expect("exe"))
        .arg("leaf")
        .arg(pidfile)
        .spawn()
        .expect("leaf");
    sleep(Duration::from_secs(60));
}

/// Runs `command` on this console with the "ignore Ctrl-C" flag it inherits set (`ignore`) or
/// cleared (`clear`), waits until `pidfile` lists `count` processes, then sends each event of
/// the comma list `events` (`c`, `break`) to the console. After each event, prints the
/// command's exit code, or `alive` if it still runs 5 s later. This process survives them.
/// The command's stdout goes to the file `$CONSOLE_EVENTS_STDOUT` names, when it is set.
#[cfg(windows)]
fn console_events(flag: &str, pidfile: &Path, count: usize, events: &str, command: &[String]) {
    use std::process::Stdio;
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn swallow(_: u32) -> i32 {
        1
    }
    // SAFETY: a null handler sets or clears the flag the command inherits; the added handler
    // only returns TRUE.
    unsafe {
        SetConsoleCtrlHandler(None, i32::from(flag == "ignore"));
        SetConsoleCtrlHandler(Some(swallow), 1);
    }
    let stdout = env::var_os("CONSOLE_EVENTS_STDOUT").map_or_else(Stdio::null, |path| {
        std::fs::File::create(path).expect("stdout file").into()
    });
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdout(stdout)
        .spawn()
        .expect("command");
    let deadline = Instant::now() + Duration::from_secs(20);
    while lines(pidfile) < count && Instant::now() < deadline {
        sleep(Duration::from_millis(10));
    }
    for event in events.split(',') {
        let event = match event {
            "c" => CTRL_C_EVENT,
            "break" => CTRL_BREAK_EVENT,
            other => panic!("unknown console event {other}"),
        };
        // SAFETY: group 0 is every process attached to this console.
        if unsafe { GenerateConsoleCtrlEvent(event, 0) } == 0 {
            eprintln!(
                "GenerateConsoleCtrlEvent failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().expect("wait") {
                println!("{}", status.code().unwrap_or(-1));
                return;
            }
            if Instant::now() > deadline {
                println!("alive");
                break;
            }
            sleep(Duration::from_millis(10));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Answers from `$FAKE_GH_DIR/script.json`: `[{"args": [...], "responses": [{"exit",
/// "stdout", "stderr", "sleep_ms"}]}]`, args matched exactly. The n-th matching call gets the
/// n-th response, the last one repeating. Every call is appended to `calls.log`, its pid to
/// `$FAKE_GH_PIDFILE` when set, and `KEY=value` (or `KEY=<unset>`) to `env.log` for each key
/// of the comma list `$FAKE_GH_ENV_KEYS`.
fn fake_gh(args: &[String]) {
    if let Some(pidfile) = env::var_os("FAKE_GH_PIDFILE") {
        record(Path::new(&pidfile));
    }
    let dir = PathBuf::from(env::var_os("FAKE_GH_DIR").expect("FAKE_GH_DIR"));
    let append = |name: &str, line: String| {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))
            .expect(name);
        writeln!(file, "{line}").expect(name);
    };
    append("calls.log", args.join(" "));
    for key in env::var("FAKE_GH_ENV_KEYS").unwrap_or_default().split(',') {
        if !key.is_empty() {
            let value = env::var(key).unwrap_or_else(|_| "<unset>".to_string());
            append("env.log", format!("{key}={value}"));
        }
    }
    let script: Vec<serde_json::Value> =
        serde_json::from_slice(&fs::read(dir.join("script.json")).expect("script.json"))
            .expect("script.json parse");
    for (index, entry) in script.iter().enumerate() {
        let pattern: Vec<&str> = entry["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|a| a.as_str().expect("arg"))
            .collect();
        if pattern != args {
            continue;
        }
        let counter = dir.join(format!("count-{index}"));
        let count: usize = fs::read_to_string(&counter)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0);
        fs::write(&counter, (count + 1).to_string()).expect("counter");
        let responses = entry["responses"].as_array().expect("responses");
        let Some(response) = responses.get(count.min(responses.len().saturating_sub(1))) else {
            eprintln!("fake gh: no response for {args:?}");
            std::process::exit(98);
        };
        if let Some(ms) = response["sleep_ms"].as_u64() {
            sleep(Duration::from_millis(ms));
        }
        print!("{}", response["stdout"].as_str().unwrap_or(""));
        eprint!("{}", response["stderr"].as_str().unwrap_or(""));
        std::process::exit(response["exit"].as_i64().unwrap_or(0) as i32);
    }
    eprintln!("fake gh: no fixture for {args:?}");
    std::process::exit(97);
}

/// A test runner over `files`, read from the cwd: each line of a file is an assertion, or an
/// action taken when a source holds a marker. Reports like `bun test` and exits 1 on a failure.
/// - `contains <file> <text>`, `absent <path>`: assertions.
/// - `when <file> <marker> <action> <argument>`: `write`, `mkdir`, `append`, `readonly` a path,
///   `say` a line and fail, `hang` 60 s unless the argument file exists, creating it first,
///   `link` / `hardlink` with the two paths of the subcommand of that name, or `move` the
///   second path onto the first.
fn fake_test(files: &[String]) {
    let (mut pass, mut fail) = (0u32, 0u32);
    for file in files {
        for line in fs::read_to_string(file).expect("test file").lines() {
            let mut words = line.splitn(2, ' ');
            let (verb, rest) = (words.next().unwrap(), words.next().unwrap_or_default());
            let holds = |file: &str, text: &str| {
                fs::read_to_string(file).is_ok_and(|content| content.contains(text))
            };
            match verb {
                "contains" | "absent" => {
                    let held = match rest.split_once(' ') {
                        Some((file, text)) if verb == "contains" => holds(file, text),
                        _ => !Path::new(rest).exists(),
                    };
                    if held {
                        pass += 1;
                    } else {
                        fail += 1;
                        eprintln!("(fail) {line}");
                    }
                }
                "when" => {
                    let mut words = rest.splitn(4, ' ');
                    let mut next = || words.next().unwrap_or_default();
                    let (file, marker, action, argument) = (next(), next(), next(), next());
                    if !holds(file, marker) {
                        continue;
                    }
                    let path = Path::new(argument);
                    let plants = matches!(action, "link" | "hardlink" | "move");
                    if let Some(parent) = path.parent().filter(|_| !plants && action != "say") {
                        fs::create_dir_all(parent).ok();
                    }
                    match action {
                        "link" | "hardlink" | "move" => {
                            let (at, target) = argument.split_once(' ').expect("two paths");
                            plant(action, at, target);
                        }
                        "write" => fs::write(path, "left behind\n").expect("write"),
                        "mkdir" => fs::create_dir_all(path).expect("mkdir"),
                        "append" => OpenOptions::new()
                            .append(true)
                            .open(path)
                            .and_then(|mut f| f.write_all(b"appended\n"))
                            .expect("append"),
                        "readonly" => {
                            let mut permissions = fs::metadata(path).expect("file").permissions();
                            permissions.set_readonly(true);
                            fs::set_permissions(path, permissions).expect("readonly");
                        }
                        "say" => {
                            fail += 1;
                            eprintln!("{argument}");
                        }
                        "hang" => {
                            if !path.exists() {
                                fs::write(path, "hanging\n").expect("flag");
                                sleep(Duration::from_secs(60));
                            }
                        }
                        "grow" => {
                            let (mib, chunk) = argument.split_once(' ').expect("MiB and chunk MiB");
                            eprintln!("\n 1 pass\n 0 fail\nRan 1 tests across 1 files. [1.0s]");
                            grow(mib.parse().expect("MiB"), chunk.parse().expect("chunk MiB"));
                        }
                        other => panic!("unknown action {other}"),
                    }
                }
                other => panic!("unknown line {other}"),
            }
        }
    }
    let ran = pass + fail;
    eprintln!(
        "\n {pass} pass\n {fail} fail\nRan {ran} tests across {} files. [1.0s]",
        files.len()
    );
    std::process::exit(i32::from(fail > 0));
}

/// A stand-in for `bun test`: `// pass`, `// fail <name>`, `// temp` and `// hang` lines of the
/// given files are what their tests do. A named pass prints its line, unless the environment is
/// one under which bun hides it. Under `FORCE_COLOR` a glyph stands for `(pass)` or `(fail)`.
fn bun_like(files: &[String]) {
    let quiet = ["CLAUDECODE", "AGENT", "REPL_ID"]
        .iter()
        .any(|key| env::var_os(key).is_some());
    let (passed, failed) = match env::var_os("FORCE_COLOR") {
        Some(_) => ("✓", "✗"),
        None => ("(pass)", "(fail)"),
    };
    let (mut pass, mut fail) = (0u32, 0u32);
    for file in files {
        eprintln!("\n{}:", file.trim_start_matches("./"));
        for line in fs::read_to_string(file).expect("test file").lines() {
            let Some(line) = line.strip_prefix("// ") else {
                continue;
            };
            match line.split_once(' ').unwrap_or((line, "")) {
                ("pass", name) => {
                    pass += 1;
                    if !name.is_empty() && !quiet {
                        eprintln!("{passed} {name} [1.00ms]");
                    }
                }
                ("fail", name) => {
                    fail += 1;
                    eprintln!("error: {name} broke\n{failed} {name} [1.00ms]");
                }
                ("temp", _) => fs::write(env::temp_dir().join("seen"), "x").expect("temp"),
                ("hang", _) => sleep(Duration::from_secs(60)),
                _ => {}
            }
        }
    }
    let ran = pass + fail;
    eprintln!(
        "\n {pass} pass\n {fail} fail\nRan {ran} tests across {} files. [1.0s]",
        files.len()
    );
    std::process::exit(i32::from(fail > 0));
}

/// A file link to a file, a junction to a folder.
fn link_to(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        if target.is_file() {
            std::os::windows::fs::symlink_file(target, link).expect("file link");
            return;
        }
        // mklink reads a forward slash as a switch.
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link.components().collect::<PathBuf>())
            .arg(target.components().collect::<PathBuf>())
            .output()
            .expect("mklink");
        assert!(made.status.success(), "mklink {}", link.display());
    }
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

/// Puts a link to `target` at `at`, setting aside what was there. `hardlink` gives the file
/// `target` a second name instead, and `move` puts `target` itself there.
fn plant(kind: &str, at: &str, target: &str) {
    let link = Path::new(at);
    if link.exists() {
        fs::rename(link, format!("{at}.aside")).expect("set aside");
    }
    match kind {
        "hardlink" => fs::hard_link(target, link).expect("hard link"),
        "move" => fs::rename(target, link).expect("move"),
        _ => link_to(link, Path::new(target)),
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let exe = env::current_exe().expect("exe");
    if exe.file_stem().is_some_and(|stem| stem == "gh") {
        return fake_gh(&args);
    }
    let rest = &args[1..];
    match args[0].as_str() {
        "fake-test" => fake_test(rest),
        "bun-like" => bun_like(rest),
        "argv-echo" => {
            for arg in rest {
                let hex: String = arg.bytes().map(|b| format!("{b:02x}")).collect();
                println!("ARG {hex}");
            }
        }
        "cwd" => println!("{}", env::current_dir().expect("cwd").display()),
        // Prints `rest[0]`, once the flag `rest[1]` exists when one is given.
        "echo" => {
            let deadline = Instant::now() + Duration::from_secs(60);
            while rest.get(1).is_some_and(|flag| !Path::new(flag).exists())
                && Instant::now() < deadline
            {
                sleep(Duration::from_millis(20));
            }
            println!("{}", rest[0]);
        }
        "env" => println!(
            "{}",
            env::var(&rest[0]).unwrap_or_else(|_| "<unset>".to_string())
        ),
        "print" => {
            let count: usize = rest[0].parse().expect("byte count");
            std::io::stdout()
                .write_all(&vec![b'x'; count])
                .expect("stdout");
        }
        // A green `bun test` summary on stderr, then `rest[0]` more bytes of it.
        "flood-stderr" => {
            let count: usize = rest[0].parse().expect("byte count");
            eprintln!("\n 1 pass\n 0 fail\nRan 1 tests across 1 files. [1.0s]");
            std::io::stderr()
                .write_all(&vec![b'x'; count])
                .expect("stderr");
        }
        "exit" => std::process::exit(rest[0].parse().expect("exit code")),
        "measure" => measure(rest),
        "hold" => hold(
            rest[0].parse().expect("MiB"),
            rest[1].parse().expect("CPU ms"),
            &rest[2..],
        ),
        // `<mine> <theirs> [mode...]`: meets, then runs `mode`.
        "meet" => {
            meet(Path::new(&rest[0]), Path::new(&rest[1]));
            if rest.len() > 2 {
                then(&rest[2..]);
            }
        }
        // `<file> <lines> <mode...>`: runs `mode` once `file` holds that many lines.
        "after" => {
            wait_for_lines(Path::new(&rest[0]), rest[1].parse().expect("lines"));
            then(&rest[2..]);
        }
        // `<pidfile> <code>`: records itself and exits.
        "sign" => {
            record(Path::new(&rest[0]));
            std::process::exit(rest[1].parse().expect("exit code"));
        }
        // `<pidfile> <ms>`: records itself and exits after that long.
        "sign-linger" => {
            record(Path::new(&rest[0]));
            sleep(Duration::from_millis(
                rest[1].parse().expect("milliseconds"),
            ));
        }
        // `<pidfile> <code>`: exits only once the process that signed `pidfile` is gone.
        "outlast" => {
            outlast(Path::new(&rest[0]));
            std::process::exit(rest[1].parse().expect("exit code"));
        }
        // `<ms> <file>`: writes `file` after that long.
        "linger" => {
            sleep(Duration::from_millis(
                rest[0].parse().expect("milliseconds"),
            ));
            fs::write(&rest[1], "").expect("write");
        }
        // Fails unless every file of `rest` exists.
        "require" => {
            if rest.iter().any(|file| !Path::new(file).exists()) {
                std::process::exit(1);
            }
        }
        "write" => fs::write(&rest[0], &rest[1]).expect("write"),
        // A package install: fills a dependency folder and counts itself in a log.
        "install" => {
            fs::create_dir_all(&rest[0]).expect("dependency folder");
            fs::write(Path::new(&rest[0]).join("dep.txt"), "dependency\n").expect("dependency");
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&rest[1])
                .and_then(|mut log| writeln!(log, "install"))
                .expect("install count");
        }
        "wait-file" => {
            let deadline = Instant::now() + Duration::from_secs(rest[1].parse().expect("seconds"));
            while !Path::new(&rest[0]).exists() && Instant::now() < deadline {
                sleep(Duration::from_millis(20));
            }
        }
        // Takes the runs/ path the gate would copy this step's log to, then fails.
        "occupy-log" => {
            let runs = Path::new(&rest[0]);
            let state = fs::read_dir(runs)
                .expect("runs dir")
                .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .find(|name| name.ends_with(".state.json"))
                .expect("a run state");
            let run_id = state.trim_end_matches(".state.json");
            let files = dokimasia::state::RunFiles::new(runs, run_id);
            fs::create_dir(files.log(dokimasia::state::LogKind::Step, &rest[1])).expect("occupy");
            std::process::exit(1);
        }
        // Makes the run state unreadable (`folder`) or, on Windows only since a rename replaces
        // a read-only file elsewhere, unwritable (`readonly`).
        "spoil-state" => {
            let state = fs::read_dir(&rest[0])
                .expect("runs dir")
                .map(|e| e.expect("entry").path())
                .find(|path| path.to_string_lossy().ends_with(".state.json"))
                .expect("a run state");
            match rest[1].as_str() {
                "folder" => {
                    fs::remove_file(&state).expect("remove");
                    fs::create_dir(&state).expect("folder");
                }
                #[cfg(windows)]
                "readonly" => {
                    let mut permissions = fs::metadata(&state).expect("state").permissions();
                    permissions.set_readonly(true);
                    fs::set_permissions(&state, permissions).expect("readonly");
                }
                other => panic!("unknown way {other}"),
            }
        }
        "tree" => {
            let pidfile = PathBuf::from(&rest[0]);
            record(&pidfile);
            #[allow(
                clippy::zombie_processes,
                reason = "the leaf must outlive this process"
            )]
            Command::new(env::current_exe().expect("exe"))
                .arg("leaf")
                .arg(&pidfile)
                .spawn()
                .expect("leaf");
            if rest[1] == "exit" {
                let deadline = Instant::now() + Duration::from_secs(10);
                while lines(&pidfile) < 2 && Instant::now() < deadline {
                    sleep(Duration::from_millis(10));
                }
                return;
            }
            sleep(Duration::from_secs(60));
        }
        "leaf" => {
            record(Path::new(&rest[0]));
            sleep(Duration::from_secs(60));
        }
        "scratch-create" => {
            let dir = Path::new(&rest[0]).join(unique("scratch"));
            fs::create_dir_all(&dir).expect("scratch dir");
            println!("{}", dir.display());
        }
        "scratch-create-link" => {
            let link = Path::new(&rest[0]).join(unique("link"));
            #[cfg(windows)]
            {
                let made = std::process::Command::new("cmd")
                    .args(["/c", "mklink", "/J"])
                    .arg(&link)
                    .arg(&rest[1])
                    .output()
                    .expect("mklink");
                assert!(made.status.success(), "mklink {}", link.display());
            }
            #[cfg(not(windows))]
            std::os::unix::fs::symlink(&rest[1], &link).expect("symlink");
            println!("{}", link.display());
        }
        "scratch-create-unless-env" => {
            if env::var_os(&rest[0]).is_some() {
                eprintln!("{} leaked into the provider", rest[0]);
                std::process::exit(9);
            }
            let dir = Path::new(&rest[1]).join(unique("scratch"));
            fs::create_dir_all(&dir).expect("scratch dir");
            println!("{}", dir.display());
        }
        "scratch-create-chatty" => {
            let dir = Path::new(&rest[0]).join(unique("scratch"));
            fs::create_dir_all(&dir).expect("scratch dir");
            println!("{}", dir.display());
            println!("created by the test provider");
        }
        // A replay step: publishes `rest[1]` at the path after `--json` and exits `rest[0]`.
        // `{dir}` in the document is the folder of that path; `-` publishes nothing. `file <dir>`
        // publishes into `dir` behind a link at the path, `folder <dir>` links its folder there.
        "replay" => {
            let dest = PathBuf::from(&rest[3]);
            if rest[1] != "-" {
                let dir = dest.parent().expect("parent");
                let through = rest.get(4).map(String::as_str);
                let published = if through == Some("file") {
                    fs::create_dir_all(&rest[5]).expect("publication folder");
                    Path::new(&rest[5]).join("published.json")
                } else {
                    dest.clone()
                };
                if through == Some("folder") {
                    link_to(dir, Path::new(&rest[5]));
                }
                let template = fs::read_to_string(&rest[1]).expect("document template");
                if template.contains("{dir}/leaf.stderr.log") {
                    fs::write(dir.join("leaf.stderr.log"), "reporter of the leaf\n").expect("log");
                }
                let folder = dir.to_string_lossy().replace('\\', "/");
                fs::write(&published, template.replace("{dir}", &folder)).expect("document");
                if through == Some("file") {
                    link_to(&dest, &published);
                }
            }
            std::process::exit(rest[0].parse().expect("exit code"));
        }
        "link" | "hardlink" => plant(&args[0], &rest[0], &rest[1]),
        "both-streams" => {
            println!("from stdout");
            eprintln!("from stderr");
        }
        "env-or-fail" => {
            if env::var_os(&rest[0]).is_some() {
                std::process::exit(1);
            }
            println!("clean");
        }
        "nested" => {
            let inner = dokimasia::runner::Spec {
                argv: vec![
                    env::current_exe().expect("exe").into_os_string(),
                    "tree".into(),
                    rest[0].clone().into(),
                    rest[1].clone().into(),
                ],
                cwd: env::current_dir().expect("cwd"),
                env: dokimasia::runner::EnvPolicy {
                    inherit: true,
                    ..Default::default()
                },
                timeout: Some(Duration::from_secs(3)),
                output: dokimasia::runner::Output::Discard,
            };
            let run = dokimasia::runner::run(&inner, &dokimasia::runner::Cancel::new());
            println!("{:?}", run.outcome);
        }
        "scratch-remove" => {
            let trash = Path::new(&rest[0]);
            let target = Path::new(&rest[1]);
            fs::rename(target, trash.join(unique("trashed"))).expect("move to trash");
        }
        // `<dir> <arrived> <release>`: always answers `dir`, a folder it hands out again at
        // every call. The first call tells it is there by writing `arrived` and answers only
        // once `release` exists; the others answer at once.
        "scratch-create-held" => {
            let dir = Path::new(&rest[0]);
            fs::create_dir_all(dir).expect("scratch dir");
            let first = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&rest[1])
                .is_ok();
            let deadline = Instant::now() + Duration::from_secs(60);
            while first && !Path::new(&rest[2]).exists() && Instant::now() < deadline {
                sleep(Duration::from_millis(20));
            }
            println!("{}", dir.display());
        }
        // `<arrived> <release> <log> <dir>`: tells it is there by writing `arrived`, answers
        // once `release` exists, then takes note of the call and removes nothing.
        "scratch-remove-held" => {
            fs::write(&rest[0], "").expect("arrived");
            let deadline = Instant::now() + Duration::from_secs(60);
            while !Path::new(&rest[1]).exists() && Instant::now() < deadline {
                sleep(Duration::from_millis(20));
            }
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&rest[2])
                .expect("remove log");
            writeln!(log, "{}", rest[3]).expect("remove log");
        }
        // `<log> <dir>`: takes note of the call and removes nothing.
        "scratch-remove-count" => {
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&rest[0])
                .expect("remove log");
            writeln!(log, "{}", rest[1]).expect("remove log");
        }
        #[cfg(windows)]
        "console-events" => console_events(
            &rest[0],
            Path::new(&rest[1]),
            rest[2].parse().expect("pid count"),
            &rest[3],
            &rest[4..],
        ),
        // `<root> <pidfile> <n>`: while `root` holds fewer than `n` entries, a plain create;
        // after that the folder is made and printed, and the command never ends.
        "scratch-create-hang" => {
            let root = Path::new(&rest[0]);
            let held = fs::read_dir(root).expect("root").count();
            let dir = root.join(unique("scratch"));
            fs::create_dir_all(&dir).expect("scratch dir");
            println!("{}", dir.display());
            if held >= rest[2].parse::<usize>().expect("answered creates") {
                hang(Path::new(&rest[1]));
            }
        }
        // `<trash> <pidfile> <dir>`: never ends on a mirror, moves any other folder.
        "scratch-remove-hang-mirror" => {
            let target = Path::new(&rest[2]);
            if target.join("repo").is_dir() {
                hang(Path::new(&rest[1]));
            } else {
                fs::rename(target, Path::new(&rest[0]).join(unique("trashed")))
                    .expect("move to trash");
            }
        }
        // `<root> <cwdfile>`: writes its working directory to `cwdfile`, then makes a folder
        // in `root`, which must exist.
        "scratch-create-cwd" => {
            let cwd = env::current_dir().expect("cwd");
            fs::write(&rest[1], cwd.display().to_string()).expect("cwd file");
            let dir = Path::new(&rest[0]).join(unique("scratch"));
            fs::create_dir(&dir).expect("scratch dir");
            println!("{}", dir.display());
        }
        // `<trash> <cwdfile> <dir>`: writes its working directory to `cwdfile`, then moves `dir`.
        "scratch-remove-cwd" => {
            let cwd = env::current_dir().expect("cwd");
            fs::write(&rest[1], cwd.display().to_string()).expect("cwd file");
            fs::rename(&rest[2], Path::new(&rest[0]).join(unique("trashed"))).expect("move");
        }
        "scratch-refuse" => {
            eprintln!("refused: folder busy");
            std::process::exit(1);
        }
        other => panic!("unknown mode {other}"),
    }
}

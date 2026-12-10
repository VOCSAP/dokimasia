//! Child process driven by the integration tests: argv echo, process trees, a fake scratch
//! provider. Not part of the shipped binary.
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

/// Runs `command` on this console, waits until `pidfile` lists `count` processes, sends a real
/// Ctrl-C to the console and prints the command's exit code. This process survives the event.
#[cfg(windows)]
fn ctrl_c(pidfile: &Path, count: usize, command: &[String]) {
    use std::process::Stdio;
    use windows_sys::Win32::System::Console::{
        CTRL_C_EVENT, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn swallow(_: u32) -> i32 {
        1
    }
    // SAFETY: a null handler with FALSE clears an inherited "ignore Ctrl-C" flag, which the
    // command would otherwise inherit; the added handler only returns TRUE.
    unsafe {
        SetConsoleCtrlHandler(None, 0);
        SetConsoleCtrlHandler(Some(swallow), 1);
    }
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdout(Stdio::null())
        .spawn()
        .expect("command");
    let deadline = Instant::now() + Duration::from_secs(20);
    while lines(pidfile) < count && Instant::now() < deadline {
        sleep(Duration::from_millis(10));
    }
    // SAFETY: group 0 is every process attached to this console.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) } == 0 {
        eprintln!(
            "GenerateConsoleCtrlEvent failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let status = child.wait().expect("wait");
    println!("{}", status.code().unwrap_or(-1));
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let rest = &args[1..];
    match args[0].as_str() {
        "argv-echo" => {
            for arg in rest {
                let hex: String = arg.bytes().map(|b| format!("{b:02x}")).collect();
                println!("ARG {hex}");
            }
        }
        "cwd" => println!("{}", env::current_dir().expect("cwd").display()),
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
        "exit" => std::process::exit(rest[0].parse().expect("exit code")),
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
        "scratch-create-unless-path" => {
            if env::var_os("PATH").is_some() {
                eprintln!("PATH leaked into the provider");
                std::process::exit(9);
            }
            let dir = Path::new(&rest[0]).join(unique("scratch"));
            fs::create_dir_all(&dir).expect("scratch dir");
            println!("{}", dir.display());
        }
        "scratch-create-chatty" => {
            let dir = Path::new(&rest[0]).join(unique("scratch"));
            fs::create_dir_all(&dir).expect("scratch dir");
            println!("{}", dir.display());
            println!("created by the test provider");
        }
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
        #[cfg(windows)]
        "ctrl-c" => ctrl_c(
            Path::new(&rest[0]),
            rest[1].parse().expect("pid count"),
            &rest[2..],
        ),
        "scratch-refuse" => {
            eprintln!("refused: folder busy");
            std::process::exit(1);
        }
        other => panic!("unknown mode {other}"),
    }
}

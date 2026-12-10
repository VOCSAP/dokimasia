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
        "scratch-remove" => {
            let trash = Path::new(&rest[0]);
            let target = Path::new(&rest[1]);
            fs::rename(target, trash.join(unique("trashed"))).expect("move to trash");
        }
        "scratch-refuse" => {
            eprintln!("refused: folder busy");
            std::process::exit(1);
        }
        other => panic!("unknown mode {other}"),
    }
}

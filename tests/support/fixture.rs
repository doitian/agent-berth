use std::env;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let exe = env::current_exe().unwrap();
    let name = exe.file_stem().unwrap().to_str().unwrap();
    if name == "hook-recorder" {
        let mut payload = String::new();
        io::stdin().read_to_string(&mut payload).unwrap();
        let berth = env::var_os("FIXTURE_BERTH_BIN").unwrap();
        let dir = PathBuf::from(env::var_os("FIXTURE_LOG_DIR").unwrap());
        let id = std::process::id();
        fs::write(dir.join(format!("{id}.payload")), &payload).unwrap();
        let mut child = command(&berth)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        let output = command(&berth).args(["list", "--json"]).output().unwrap();
        assert!(output.status.success());
        fs::write(dir.join(format!("{id}.sessions")), output.stdout).unwrap();
    } else if name == "codex" && args == ["test-hook"] {
        let mut payload = String::new();
        io::stdin().read_to_string(&mut payload).unwrap();
        let recorder = exe.with_file_name(format!("hook-recorder{}", env::consts::EXE_SUFFIX));
        let mut child = command(recorder.as_os_str())
            .args(["notify", "--provider", "codex"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        fs::write(env::var_os("FIXTURE_AGENT_REPORT").unwrap(), "ready").unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    } else if name == "claude" && args == ["agents", "--json"] {
        if let Ok(counter) = env::var("FIXTURE_CLAUDE_COUNT_FILE")
            && let Ok(mut file) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(counter)
        {
            let _ = writeln!(file, "1");
        }
        if let Ok(marker) = env::var("FIXTURE_CLAUDE_STARTED_FILE") {
            let _ = fs::write(marker, "started");
        }
        if let Ok(always_fail) = env::var("FIXTURE_CLAUDE_ALWAYS_FAIL_DELAY_MS")
            && let Ok(ms) = always_fail.trim().parse::<u64>()
        {
            std::thread::sleep(Duration::from_millis(ms));
            std::process::exit(1);
        }
        if let Ok(delay_file) = env::var("FIXTURE_CLAUDE_DELAY_ONCE_FILE")
            && let Ok(text) = fs::read_to_string(&delay_file)
        {
            let _ = fs::remove_file(&delay_file);
            if let Ok(ms) = text.trim().parse::<u64>() {
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
        if let Ok(fail_file) = env::var("FIXTURE_CLAUDE_FAIL_ONCE_FILE")
            && fs::remove_file(&fail_file).is_ok()
        {
            std::process::exit(1);
        }
        if let Ok(file) = env::var("FIXTURE_CLAUDE_AGENTS_FILE")
            && let Ok(text) = fs::read_to_string(file)
        {
            print!("{text}");
        } else {
            println!("[]");
        }
    } else if name == "opencode" && args.first().map(String::as_str) == Some("session") {
        if let Ok(export) = env::var("FIXTURE_OPENCODE_EXPORT") {
            print!("{export}");
        }
    } else if name == "fzf" {
        let mut input = String::new();
        io::stdin().read_to_string(&mut input).unwrap();
        match env::var("FIXTURE_FZF_PICK").ok() {
            Some(needle) => {
                for line in input.lines().filter(|line| line.contains(&needle)) {
                    println!("{line}");
                }
            }
            None => {
                if let Some(line) = input.lines().next() {
                    println!("{line}");
                }
            }
        }
    } else if name == "tmux" {
        if args.iter().any(|arg| arg == "list-panes") {
            if let Ok(panes) = env::var("FIXTURE_TMUX_PANES") {
                print!("{panes}");
            }
        }
        if args.iter().any(|arg| arg == "list-clients") {
            if let Ok(clients) = env::var("FIXTURE_TMUX_CLIENTS") {
                print!("{clients}");
            }
        }
        if args.iter().any(|arg| arg == "capture-pane") {
            if let Ok(text) = env::var("FIXTURE_TMUX_CAPTURE") {
                print!("{text}");
            }
        }
        if args.iter().any(|arg| arg == "new-window") && args.iter().any(|arg| arg == "-P") {
            println!("%1");
        }
        let mut log = args.join("\n");
        if args.iter().any(|arg| arg == "-C") {
            log.push_str("\n--stdin--\n");
            for line in io::stdin().lock().lines() {
                let line = line.unwrap();
                log.push_str(&line);
                log.push('\n');
                if line == "detach-client" {
                    break;
                }
            }
        }
        let dir = PathBuf::from(env::var_os("FIXTURE_LOG_DIR").unwrap());
        fs::write(dir.join(format!("{}.txt", std::process::id())), log).unwrap();
        if args.iter().any(|arg| arg == "has-session") {
            std::process::exit(1);
        }
    } else if (name == "codex" && args.first().map(String::as_str) == Some("queue"))
        || (name == "opencode" && args.first().map(String::as_str) == Some("api"))
    {
        let dir = PathBuf::from(env::var_os("FIXTURE_LOG_DIR").unwrap());
        fs::write(
            dir.join(format!("{}.send", std::process::id())),
            format!("{name}\n{}", args.join("\n")),
        )
        .unwrap();
    } else if name == "herdr-core" {
        if args.first().map(String::as_str) == Some("herdr-serve") {
            #[cfg(unix)]
            {
                use std::os::unix::net::UnixListener;
                let _ = fs::remove_file(&args[1]);
                let listener = UnixListener::bind(&args[1]).unwrap();
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let mut line = String::new();
                    if io::BufReader::new(&stream).read_line(&mut line).is_err() {
                        continue;
                    }
                    let terminals = fs::read_to_string(&args[2]).unwrap_or_else(|_| "[]".into());
                    let response = format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"terminals\":{terminals},\"hidden_finished\":0,\"machines\":[]}}}}\n"
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            }
            #[cfg(not(unix))]
            panic!("herdr-serve is unix-only");
            return;
        }
        let dir = PathBuf::from(env::var_os("FIXTURE_LOG_DIR").unwrap());
        let log = args.join("\n");
        match args.first().map(String::as_str) {
            Some("run") => {
                let address = env::var("FIXTURE_HERDR_ADDRESS").unwrap_or_else(|_| "t9".into());
                println!("{{\"address\":\"{address}\"}}");
            }
            Some("read") => {
                if let Ok(text) = env::var("FIXTURE_HERDR_READ") {
                    print!("{text}");
                }
            }
            _ => {}
        }
        fs::write(dir.join(format!("hc-{}.txt", std::process::id())), log).unwrap();
    } else if name == "test-agent" {
        let report = format!(
            "{}\n{}\n{}\n{}",
            args.join("\n"),
            env::current_dir().unwrap().display(),
            env::var("AGENT_BERTH_SOCK").unwrap(),
            env::var("XDG_STATE_HOME").unwrap(),
        );
        let path = PathBuf::from(env::var_os("FIXTURE_AGENT_REPORT").unwrap());
        let pending = path.with_extension("pending");
        fs::write(&pending, report).unwrap();
        fs::rename(pending, path).unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    } else {
        panic!("unexpected fixture invocation: {name} {args:?}");
    }
}

fn command(program: &std::ffi::OsStr) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

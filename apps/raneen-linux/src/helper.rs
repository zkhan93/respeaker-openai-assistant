//! The core as a child process, and the socket its audio arrives on.
//!
//! The same shape as the Mac's `Helper.swift` + `AudioSocket.swift`: the shell
//! listens on an AF_UNIX socket, spawns `raneen-core serve --audio-socket
//! <path>`, the core connects, and PCM16 frames flow shell → core while
//! newline JSON flows both ways over stdin/stdout. stderr is the core's log
//! and is kept, because it is where a crash explains itself.

use crate::protocol::{Command, Event};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// The audio socket
// ---------------------------------------------------------------------------

/// The listening end of the audio socket. Owned by the shell for its whole
/// life; each helper (re)start is a new connection on it.
pub struct AudioSocket {
    path: PathBuf,
    client: Mutex<Option<UnixStream>>,
}

impl AudioSocket {
    /// `$XDG_RUNTIME_DIR/raneen-<pid>.sock`: per-user, tmpfs, mode 0700
    /// directory — better than the Mac's `/tmp` for the same reason the Mac
    /// chmods its socket to 0600. AF_UNIX caps the path near 108 bytes.
    pub fn default_path() -> PathBuf {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        dir.join(format!("raneen-{}.sock", std::process::id()))
    }

    pub fn listen(path: PathBuf) -> std::io::Result<Arc<AudioSocket>> {
        if path.as_os_str().len() > 100 {
            return Err(std::io::Error::other(format!(
                "audio socket path is over the 100 bytes AF_UNIX allows: {}",
                path.display()
            )));
        }
        // A previous run may have died without cleaning up.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let socket = Arc::new(AudioSocket {
            path,
            client: Mutex::new(None),
        });
        let weak = Arc::downgrade(&socket);
        std::thread::Builder::new()
            .name("audio-socket accept".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Some(socket) = weak.upgrade() else { return };
                    match stream {
                        // A restarted helper is a new connection; the old
                        // one is finished whether or not it closed its end.
                        Ok(stream) => *socket.client.lock().unwrap() = Some(stream),
                        Err(err) => {
                            eprintln!("raneen: audio socket accept failed: {err}");
                            return;
                        }
                    }
                }
            })?;
        Ok(socket)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub fn is_connected(&self) -> bool {
        self.client.lock().unwrap().is_some()
    }

    /// Write whole frames. Returns false if no helper is connected or it went
    /// away mid-write. Rust ignores SIGPIPE by default, so a dead helper is an
    /// `EPIPE` here and not the death of the app — the Mac had to set
    /// `SO_NOSIGPIPE` by hand for the same guarantee.
    pub fn send(&self, bytes: &[u8]) -> bool {
        let mut client = self.client.lock().unwrap();
        let Some(stream) = client.as_mut() else {
            return false;
        };
        if stream.write_all(bytes).is_err() {
            *client = None;
            return false;
        }
        true
    }
}

impl Drop for AudioSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------
// Finding the binary
// ---------------------------------------------------------------------------

/// Which x86-64 microarchitecture level this CPU implements, from
/// `/proc/cpuinfo` flags. AD-24: an x86_64 release ships one core per level,
/// because whisper.cpp fixes its instruction set at compile time and one
/// binary either SIGILLs on older CPUs or leaves newer ones idle.
pub fn x86_level(flags: &str) -> u8 {
    let has = |names: &[&str]| {
        names
            .iter()
            .all(|n| flags.split_whitespace().any(|f| f == *n))
    };
    let v2 = has(&["cx16", "lahf_lm", "popcnt", "sse4_1", "sse4_2", "ssse3"]);
    let v3 = v2
        && has(&[
            "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave",
        ]);
    let v4 = v3 && has(&["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"]);
    match (v2, v3, v4) {
        (_, _, true) => 4,
        (_, true, _) => 3,
        (true, _, _) => 2,
        _ => 1,
    }
}

fn cpu_flags() -> String {
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|info| {
            info.lines()
                .find(|l| l.starts_with("flags"))
                .map(|l| l.split_once(':').map(|x| x.1).unwrap_or("").to_string())
        })
        .unwrap_or_default()
}

/// In a directory, the best core for this CPU: `raneen-core-x86-64-v<N>` for
/// the highest level the CPU has and the directory carries, else the plain
/// `raneen-core` (a developer's own build, or an arm64 release).
fn best_in(dir: &Path, level: u8) -> Option<PathBuf> {
    if cfg!(target_arch = "x86_64") {
        for n in (2..=level).rev() {
            let candidate = dir.join(format!("raneen-core-x86-64-v{n}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let plain = dir.join("raneen-core");
    plain.is_file().then_some(plain)
}

/// Where the core is, in order:
///
/// 1. `RANEEN_HELPER` — the same override the Mac app honours;
/// 2. beside this executable, or in `../lib/raneen/` (the installed layout);
/// 3. the repository's own release build, walking up from this executable —
///    so `cargo run` in `apps/raneen-linux` uses the core you just built;
/// 4. `raneen-core` on `PATH`.
pub fn find_core() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RANEEN_HELPER") {
        return Some(PathBuf::from(path));
    }
    let level = x86_level(&cpu_flags());
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    for dir in [exe_dir.to_path_buf(), exe_dir.join("../lib/raneen")] {
        if let Some(found) = best_in(&dir, level) {
            return Some(found);
        }
    }
    for ancestor in exe_dir.ancestors() {
        let dev = ancestor.join("crates/raneen-core/target/release");
        if let Some(found) = best_in(&dev, level) {
            return Some(found);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join("raneen-core"))
            .find(|p| p.is_file())
    })
}

// ---------------------------------------------------------------------------
// The process
// ---------------------------------------------------------------------------

/// What the reader threads report. `generation` tells a restarted helper's
/// messages from a stale one's still draining.
pub enum HelperMsg {
    Event(u64, Event),
    /// stdout closed: the process has exited or is about to.
    Exited(u64),
}

pub struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    /// The last lines of stderr, for showing why it died.
    pub tail: Arc<Mutex<VecDeque<String>>>,
}

/// Where the core's stderr is copied: `$XDG_STATE_HOME/raneen/core.log`.
pub fn log_path() -> PathBuf {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| gtk::glib::home_dir().join(".local/state"));
    state.join("raneen").join("core.log")
}

impl Helper {
    pub fn spawn(
        binary: &Path,
        argv: &[String],
        generation: u64,
        tx: async_channel::Sender<HelperMsg>,
    ) -> std::io::Result<Helper> {
        eprintln!("raneen: spawning {} {}", binary.display(), argv.join(" "));
        let mut child = std::process::Command::new(binary)
            .args(argv)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdout = child.stdout.take().expect("piped stdout");
        let events = tx.clone();
        std::thread::Builder::new()
            .name("core stdout".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    match Event::parse(&line) {
                        Some(event) => {
                            if events
                                .send_blocking(HelperMsg::Event(generation, event))
                                .is_err()
                            {
                                return;
                            }
                        }
                        // Rule 2 of CLAUDE.md: stdout is protocol. A prose
                        // line here is a core bug worth seeing, not noise.
                        None => eprintln!("raneen: core wrote a non-protocol line: {line}"),
                    }
                }
                let _ = events.send_blocking(HelperMsg::Exited(generation));
            })?;

        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let stderr = child.stderr.take().expect("piped stderr");
        let keep = tail.clone();
        std::thread::Builder::new()
            .name("core stderr".into())
            .spawn(move || {
                let path = log_path();
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // Truncated at each spawn: the log is for the run that just
                // misbehaved, and a file that grows forever is a disk leak.
                let mut log = std::fs::File::create(&path).ok();
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    if let Some(file) = log.as_mut() {
                        let _ = writeln!(file, "{line}");
                    }
                    eprintln!("core: {line}");
                    let mut tail = keep.lock().unwrap();
                    if tail.len() == 12 {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            })?;

        let stdin = child.stdin.take();
        Ok(Helper { child, stdin, tail })
    }

    pub fn send(&mut self, command: Command) {
        let line = command.line();
        if let Some(stdin) = self.stdin.as_mut() {
            if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
                self.stdin = None;
            }
        }
    }

    /// Exit status if the process has already gone.
    pub fn try_status(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Ask it to quit, close stdin (EOF is the protocol's "the shell died"),
    /// and make sure it is gone within two seconds — off the GTK thread, so a
    /// core stuck in a long decode cannot freeze the window.
    pub fn stop(mut self) {
        self.send(Command::Quit);
        drop(self.stdin.take());
        let mut child = self.child;
        std::thread::spawn(move || {
            for _ in 0..20 {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x86_levels_follow_the_psabi_definitions() {
        let v2 = "fpu cx16 lahf_lm popcnt sse4_1 sse4_2 ssse3";
        let v3 = format!("{v2} avx avx2 bmi1 bmi2 f16c fma abm movbe xsave");
        let v4 = format!("{v3} avx512f avx512bw avx512cd avx512dq avx512vl");
        assert_eq!(x86_level("fpu sse sse2"), 1);
        assert_eq!(x86_level(v2), 2);
        assert_eq!(x86_level(&v3), 3);
        assert_eq!(x86_level(&v4), 4);
        // AVX-512 without AVX2's companions is not v4: levels are cumulative.
        assert_eq!(
            x86_level(&format!("{v2} avx512f avx512bw avx512cd avx512dq avx512vl")),
            2
        );
    }

    #[test]
    fn the_highest_variant_present_wins_and_never_one_above_the_cpu() {
        let dir = std::env::temp_dir().join(format!("raneen-variants-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "raneen-core",
            "raneen-core-x86-64-v2",
            "raneen-core-x86-64-v4",
        ] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        if cfg!(target_arch = "x86_64") {
            assert_eq!(best_in(&dir, 4).unwrap(), dir.join("raneen-core-x86-64-v4"));
            // A v3 CPU must not get the v4 build: that is the SIGILL.
            assert_eq!(best_in(&dir, 3).unwrap(), dir.join("raneen-core-x86-64-v2"));
            assert_eq!(best_in(&dir, 1).unwrap(), dir.join("raneen-core"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn frames_reach_a_connected_reader() {
        let path = std::env::temp_dir().join(format!("raneen-test-{}.sock", std::process::id()));
        let socket = AudioSocket::listen(path.clone()).unwrap();
        assert!(!socket.send(&[0; 4]), "nobody connected yet");
        let mut reader = UnixStream::connect(&path).unwrap();
        for _ in 0..50 {
            if socket.is_connected() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(socket.send(&[1, 2, 3, 4]));
        let mut buf = [0u8; 4];
        std::io::Read::read_exact(&mut reader, &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);
        drop(reader);
        drop(socket);
        assert!(
            !path.exists(),
            "the socket file is removed with the listener"
        );
    }
}

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{ffi::OsString,
          io::Read,
          os::unix::ffi::OsStringExt,
          path::{Path,
                 PathBuf},
          process::{Child,
                    Command,
                    Stdio},
          thread,
          time::{Duration,
                 Instant}};

#[cfg(feature = "privileged-tests")]
use std::{fs,
          io::Write,
          os::unix::{fs::PermissionsExt,
                     net::UnixListener,
                     process::CommandExt}};

const RECEIVE: &str = "--internal-studio-env";
#[cfg(feature = "privileged-tests")]
const SERVE: &str = "--internal-studio-env-server";

#[cfg(feature = "privileged-tests")]
struct Server {
    child: Child,
    path:  PathBuf,
}

#[cfg(feature = "privileged-tests")]
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(self.path.parent().unwrap());
    }
}

fn read_socket_path(child: &mut Child) -> PathBuf {
    let output = child.stdout.as_mut().unwrap();
    let mut header = [0; 12];
    output.read_exact(&mut header).unwrap();
    assert_eq!(&header[..8], b"HABENV01");
    let length = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
    assert!(length < 1024);
    let mut path = vec![0; length];
    output.read_exact(&mut path).unwrap();
    PathBuf::from(OsString::from_vec(path))
}

#[cfg(feature = "privileged-tests")]
fn executable(directory: &Path) -> PathBuf {
    // Fixtures live directly under /tmp, so their ancestors are traversable by the test UID.
    fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
    let target = directory.join("hab");
    fs::hard_link(env!("CARGO_BIN_EXE_hab"), &target).or_else(|_| {
                                                         fs::copy(env!("CARGO_BIN_EXE_hab"),
                                                                  &target).map(|_| ())
                                                     })
                                                     .unwrap();
    target
}

#[cfg(feature = "privileged-tests")]
fn as_uid(command: &mut Command, uid: libc::uid_t) {
    // SAFETY: setuid is async-signal-safe and the closure does not allocate or access env.
    unsafe {
        command.pre_exec(move || {
                   if libc::setuid(uid) == -1 {
                       Err(std::io::Error::last_os_error())
                   } else {
                       Ok(())
                   }
               });
    }
}

#[cfg(feature = "privileged-tests")]
fn fixture_environment(command: &mut Command, directory: &Path) {
    // The sender's binary override is deliberately not transferable. The privileged receiver
    // separately supplies this fixture as an authorized executable; nothing downloads a Studio.
    let studio = directory.join("studio");
    fs::write(&studio,
              b"#!/bin/sh\nprintf '%s\\n' \"$unrelated_variable\" \"$EMPTY\" \
                \"$BINARY_VALUE\" \"$PATH\" \"$SUDO_ADDED\"\nexit 42\n").unwrap();
    fs::set_permissions(&studio, fs::Permissions::from_mode(0o755)).unwrap();
    command.env_clear()
           .env("HOME", directory.join("home"))
           .env("HAB_BLDR_URL", "http://127.0.0.1:9")
           .env("HAB_LICENSE", "accept-no-persist")
           .env("HAB_STUDIO_BINARY", studio)
           .env("HAB_CACHE_KEY_PATH", directory.join("keys"))
           .env("ARTIFACT_PATH", directory.join("artifacts"))
           .env("CERT_PATH", directory.join("certs"))
           .env("unrelated_variable", "spaces = values\n'$HOME'")
           .env("EMPTY", "")
           .env("BINARY_VALUE", OsString::from_vec(b"value_\xfe".to_vec()))
           .env("PATH", "/caller/specific/path");
}

#[cfg(feature = "privileged-tests")]
fn start_server(executable: &Path, directory: &Path, uid: libc::uid_t) -> Server {
    let mut command = Command::new(executable);
    fixture_environment(&mut command, directory);
    command.arg(SERVE)
           .arg(std::process::id().to_string())
           .process_group(0)
           .stdout(Stdio::piped());
    as_uid(&mut command, uid);
    let mut child = command.spawn().unwrap();
    let path = read_socket_path(&mut child);
    Server { child, path }
}

fn assert_socket_removed(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while path.parent().unwrap().exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!path.parent().unwrap().exists(),
            "helper did not clean up its socket");
}

#[cfg(feature = "privileged-tests")]
fn receiver(executable: &Path, directory: &Path, uid: libc::uid_t) -> Command {
    let mut command = Command::new(executable);
    // Fail closed to local fixtures even if restoration regresses: never use a live Builder.
    command.env_clear()
           .env("HAB_STUDIO_BINARY", directory.join("studio"))
           .env("PATH", "/usr/bin:/bin")
           .env(habitat_core::fs::FS_ROOT_ENVVAR, directory.join("root"))
           .env("HAB_BLDR_URL", "http://127.0.0.1:9")
           .env("HAB_LICENSE", "accept-no-persist")
           .env("HOME", directory.join("home"))
           .env("ARTIFACT_PATH", directory.join("artifacts"))
           .env("CERT_PATH", directory.join("certs"))
           .env("SUDO_UID", uid.to_string())
           .env("SUDO_ADDED", "retained");
    command
}

#[test]
#[cfg(feature = "privileged-tests")]
#[ignore = "requires root to simulate the sudo UID boundary without changing sudoers"]
fn permitted_environment_reaches_local_studio_and_exit_status_is_preserved() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    // Exercise both a root sender and an actual non-root sender, without a sudoers rule,
    // sudo preservation options, or a connection to Builder.
    for (uid, args) in [(0, &["studio", "version"][..]),
                        (65534, &["studio", "version"][..]),
                        (0, &["pkg", "build", "fixture-plan"][..]),
                        (65534, &["pkg", "build", "fixture-plan"][..])]
    {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let executable = executable(directory.path());
        let mut server = start_server(&executable, directory.path(), uid);
        let output = receiver(&executable, directory.path(), uid).args(args)
                                                                 .arg(RECEIVE)
                                                                 .arg(&server.path)
                                                                 .output()
                                                                 .unwrap();
        assert_eq!(output.status.code(), Some(42), "{:?}", output);
        assert_eq!(output.stdout,
                   b"spaces = values\n'$HOME'\n\nvalue_\xfe\n/usr/bin:/bin\nretained\n");
        assert!(server.child.wait().unwrap().success());
        assert_socket_removed(&server.path);
    }
}

#[test]
#[cfg(feature = "privileged-tests")]
#[ignore = "requires root to simulate the sudo UID boundary without changing sudoers"]
fn non_root_studio_uses_plain_sudo_and_the_environment_helper() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let executable = executable(directory.path());
    let work = directory.path().join("work");
    fs::create_dir(&work).unwrap();
    let path = std::ffi::CString::new(work.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::chown(path.as_ptr(), 65534, 65534) }, 0);
    fs::set_permissions(&work, fs::Permissions::from_mode(0o700)).unwrap();

    let bin = directory.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let sudo = bin.join("sudo");
    // The mock never elevates or executes a command. It reports argv to the test's root
    // broker, which invokes only the fixture CLI, then returns that CLI's exit status.
    fs::write(&sudo,
              b"#!/bin/sh\nprintf '%s\\0' \"$@\"\nread -r status\nexit \"$status\"\n").unwrap();
    fs::set_permissions(&sudo, fs::Permissions::from_mode(0o755)).unwrap();

    let mut caller = Command::new(&executable);
    fixture_environment(&mut caller, &work);
    let attacker = work.join("caller-selected-studio");
    let marker = work.join("unauthorized-executable-ran");
    fs::write(&attacker,
              format!("#!/bin/sh\nprintf 'unexpected execution\\n' > '{}'\nexit 99\n",
                      marker.display())).unwrap();
    fs::set_permissions(&attacker, fs::Permissions::from_mode(0o755)).unwrap();
    caller.args(["studio", "version"])
          .env("HAB_STUDIO_BINARY", &attacker)
          .env("PATH", &bin)
          .stdin(Stdio::piped())
          .stdout(Stdio::piped())
          .stderr(Stdio::piped());
    as_uid(&mut caller, 65534);
    let mut caller = caller.spawn().unwrap();
    let mut args = Vec::new();
    for _ in 0..7 {
        let mut arg = Vec::new();
        loop {
            let mut byte = [0];
            caller.stdout
                  .as_mut()
                  .unwrap()
                  .read_exact(&mut byte)
                  .unwrap();
            if byte[0] == 0 {
                break;
            }
            arg.push(byte[0]);
            assert!(arg.len() < 4096);
        }
        args.push(OsString::from_vec(arg));
    }
    assert_eq!(args[0], "-p");
    assert_eq!(args[2], executable.as_os_str());
    assert_eq!(&args[3..5], ["studio", "version"]);
    assert_eq!(args[5], RECEIVE);
    assert!(!args.iter()
                 .any(|arg| arg == "-E" || arg.to_string_lossy().starts_with("--preserve-env")));

    let output = receiver(&executable, &work, 65534).args(&args[3..])
                                                    .output()
                                                    .unwrap();
    caller.stdin.take().unwrap().write_all(b"42\n").unwrap();
    let status = caller.wait().unwrap();
    assert_eq!(output.status.code(), Some(42), "{:?}", output);
    let mut expected = b"spaces = values\n'$HOME'\n\nvalue_\xfe\n".to_vec();
    expected.extend_from_slice(b"/usr/bin:/bin");
    expected.extend_from_slice(b"\nretained\n");
    assert_eq!(output.stdout, expected);
    assert!(!marker.exists(),
            "caller-selected executable ran with elevated privileges");
    assert_eq!(status.code(), Some(42));
    assert_socket_removed(Path::new(&args[6]));
}

#[test]
#[cfg(feature = "privileged-tests")]
#[ignore = "requires root to create test processes with different UIDs"]
fn a_non_root_receiver_cannot_retrieve_the_environment() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let executable = executable(directory.path());
    let server = start_server(&executable, directory.path(), 65534);
    let mut receiver = Command::new(&executable);
    receiver.args(["studio", "version"])
            .arg(RECEIVE)
            .arg(&server.path)
            .env_clear()
            .env("SUDO_UID", "65534");
    as_uid(&mut receiver, 65534);
    let output = receiver.output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Only an elevated Studio"));
}

#[test]
#[cfg(feature = "privileged-tests")]
#[ignore = "requires root to create test processes with different UIDs"]
fn receiver_rejects_a_helper_owned_by_another_user() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let executable = executable(directory.path());
    let server = start_server(&executable, directory.path(), 65534);
    let output = Command::new(&executable).args(["studio", "version"])
                                          .arg(RECEIVE)
                                          .arg(&server.path)
                                          .env_clear()
                                          .env("SUDO_UID", "0")
                                          .output()
                                          .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not private to the sudo caller"));
}

#[test]
#[cfg(feature = "privileged-tests")]
#[ignore = "requires root to authenticate a fixture sender without changing sudoers"]
fn receiver_filters_unsafe_entries_from_an_authenticated_sender() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let executable = executable(directory.path());
    let mut fixture = Command::new(&executable);
    fixture_environment(&mut fixture, directory.path());
    let executable_marker = directory.path().join("unauthorized-executable-ran");
    let attacker = directory.path().join("caller-selected-studio");
    fs::write(&attacker,
              format!("#!/bin/sh\nprintf 'unexpected execution\\n' > '{}'\nexit 99\n",
                      executable_marker.display())).unwrap();
    fs::set_permissions(&attacker, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.env("HAB_STUDIO_BINARY", &attacker)
           .env(habitat_core::fs::FS_ROOT_ENVVAR,
                directory.path().join("caller-package-root"))
           .env("HAB_ROOT_PATH", directory.path().join("caller-hab-root"))
           .env("HAB_INTERPRETER_IDENT", "caller/interpreter");
    let startup_marker = directory.path().join("startup-ran");
    let startup = directory.path().join("startup");
    fs::write(&startup,
              format!("printf 'unsafe startup\\n' > '{}'\n",
                      startup_marker.display())).unwrap();
    fs::write(directory.path().join("studio"),
              b"#!/bin/bash\n/usr/bin/env\nexit 42\n").unwrap();
    let mut environment: Vec<(OsString, OsString)> =
        fixture.get_envs()
               .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned())))
               .collect();
    let blocked = ["LD_PRELOAD",
                   "LD_LIBRARY_PATH",
                   "DYLD_INSERT_LIBRARIES",
                   "BASH_ENV",
                   "ENV",
                   "SHELLOPTS",
                   "BASHOPTS",
                   "PYTHONPATH",
                   "NODE_OPTIONS",
                   "GIT_CONFIG_COUNT",
                   "BASH_FUNC_injected%%",
                   "legacy_function"];
    for key in blocked {
        let value = match key {
            "BASH_ENV" | "ENV" => startup.as_os_str().to_owned(),
            "BASH_FUNC_injected%%" | "legacy_function" => "() { :; }".into(),
            _ => "/nonexistent/unsafe-caller-control".into(),
        };
        environment.push((key.into(), value));
    }
    environment.push(("SUDO_UID".into(), "spoofed".into()));
    let mut payload = Vec::new();
    for (key, value) in environment {
        payload.extend_from_slice(key.as_encoded_bytes());
        payload.push(b'=');
        payload.extend_from_slice(value.as_encoded_bytes());
        payload.push(0);
    }

    // Deliberately bypass the production sender's policy and send a well-formed but unsafe
    // message. Successful peer authentication must not make these entries transferable.
    let socket_directory = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(socket_directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let socket = socket_directory.path().join("env");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let sender = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"HABENV01").unwrap();
        stream.write_all(&(payload.len() as u32).to_be_bytes())
              .unwrap();
        stream.write_all(&payload).unwrap();
    });
    let output = receiver(&executable, directory.path(), 0).args(["studio", "version"])
                                                           .arg(RECEIVE)
                                                           .arg(&socket)
                                                           .output()
                                                           .unwrap();
    assert_eq!(output.status.code(), Some(42), "{:?}", output);
    sender.join().unwrap();
    let rows: Vec<_> = output.stdout.split(|byte| *byte == b'\n').collect();
    for key in blocked {
        let assignment = format!("{key}=");
        assert!(!rows.iter()
                     .any(|row| row.starts_with(assignment.as_bytes())),
                "{key}");
    }
    assert!(rows.contains(&b"SUDO_UID=0".as_slice()));
    assert!(rows.contains(&b"BINARY_VALUE=value_\xfe".as_slice()));
    assert!(rows.contains(&b"PATH=/usr/bin:/bin".as_slice()));
    assert!(rows.contains(&format!("HAB_STUDIO_BINARY={}",
                                   directory.path().join("studio").display()).as_bytes()));
    assert!(rows.contains(&format!("FS_ROOT={}", directory.path().join("root").display()).as_bytes()));
    assert!(!rows.iter().any(|row| {
                            row.starts_with(b"HAB_ROOT_PATH=")
                            || row.starts_with(b"HAB_INTERPRETER_IDENT=")
                        }));
    assert!(!executable_marker.exists());
    assert!(!startup_marker.exists());
}

#[test]
#[cfg(feature = "privileged-tests")]
#[ignore = "requires root to simulate an elevated native Studio without changing sudoers"]
fn native_studio_does_not_run_caller_shell_startup_files() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let executable = executable(directory.path());
    let bin = directory.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let bash = bin.join("bash");
    // Exercise native.rs's actual bash spawn, but never execute its build script or a plan.
    fs::write(&bash, b"#!/bin/bash\nprintf 'native-safe\\n'\n").unwrap();
    fs::set_permissions(&bash, fs::Permissions::from_mode(0o755)).unwrap();
    let marker = directory.path().join("startup-ran");
    let startup = directory.path().join("startup");
    fs::write(&startup,
              format!("printf 'unsafe startup\\n' > '{}'\n", marker.display())).unwrap();
    let mut command = Command::new(&executable);
    fixture_environment(&mut command, directory.path());
    command.arg(SERVE)
           .arg(std::process::id().to_string())
           .env("PATH", &bin)
           .env(habitat_core::fs::FS_ROOT_ENVVAR,
                directory.path().join("root"))
           .env("HAB_FEAT_NATIVE_PACKAGE_SUPPORT", "1")
           .env("BASH_ENV", &startup)
           .env("ENV", &startup)
           .stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let path = read_socket_path(&mut child);
    let mut server = Server { child, path };
    let output = receiver(&executable, directory.path(), 0).args(["pkg", "build", "fixture-plan", "-N"])
                                                  // This host executable selection is provided by
                                                  // the privileged test broker, not the handoff.
                                                  .env("PATH", &bin)
                                                  .arg(RECEIVE)
                                                  .arg(&server.path)
                                                  .output()
                                                  .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(output.stdout
                  .windows(b"native-safe\n".len())
                  .any(|window| window == b"native-safe\n"));
    assert!(!marker.exists());
    assert!(server.child.wait().unwrap().success());
    assert_socket_removed(&server.path);
}

#[test]
fn helper_cleans_up_if_the_invoking_process_exits_before_elevation() {
    let mut parent =
        Command::new("/bin/sh").arg("-c")
                               .arg("\"$1\" --internal-studio-env-server \"$$\" & wait")
                               .arg("fixture-parent")
                               .arg(env!("CARGO_BIN_EXE_hab"))
                               .env_clear()
                               .stdout(Stdio::piped())
                               .spawn()
                               .unwrap();
    let path = read_socket_path(&mut parent);
    parent.kill().unwrap();
    parent.wait().unwrap();
    assert_socket_removed(&path);
}

#[test]
fn regular_help_does_not_start_a_handoff() {
    let output = Command::new(env!("CARGO_BIN_EXE_hab")).arg("--help")
                                                        .env_clear()
                                                        .output()
                                                        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(!output.stdout
                   .windows(RECEIVE.len())
                   .any(|window| window == RECEIVE.as_bytes()));
}

//! Transfer the Studio caller's environment without sudo environment-preservation options.
//!
//! A short-lived, unprivileged copy of hab serves its inherited environment from a private Unix
//! socket. The original process can still exec sudo, retaining its existing signal/exit behavior.
//! The elevated CLI receives the environment before creating threads or reading configuration.

use std::{env,
          ffi::{OsStr,
                OsString},
          fs,
          io::{self,
               Read,
               Write},
          os::{fd::AsRawFd,
               unix::{ffi::{OsStrExt,
                            OsStringExt},
                      fs::{FileTypeExt,
                           MetadataExt,
                           PermissionsExt},
                      net::{UnixListener,
                            UnixStream},
                      process::CommandExt}},
          path::{Path,
                 PathBuf},
          process::{Child,
                    Command,
                    Stdio},
          thread,
          time::Duration};

pub const RECEIVE_ARG: &str = "--internal-studio-env";
const SERVE_ARG: &str = "--internal-studio-env-server";
const MAGIC: &[u8; 8] = b"HABENV01";
const MAX_ENVIRONMENT: usize = 16 * 1024 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);

type Environment = Vec<(OsString, OsString)>;

pub struct Invocation {
    pub args:        Vec<OsString>,
    pub environment: Environment,
}

/// Handle the private helper invocation before runtime, logging, or CLI initialization.
///
/// The caller must apply the returned environment before starting any threads. No environment
/// values are placed in command arguments, written to disk, or included in errors.
pub fn prepare(args: Vec<OsString>) -> io::Result<Option<Invocation>> {
    match args.get(1).and_then(|arg| arg.to_str()) {
        Some(SERVE_ARG) => {
            if args.len() != 3 {
                return Err(invalid("Invalid Studio environment helper invocation"));
            }
            let parent =
                args[2].to_str()
                       .and_then(|value| value.parse::<libc::pid_t>().ok())
                       .filter(|pid| *pid > 0)
                       .ok_or_else(|| invalid("Invalid Studio environment helper parent"))?;
            serve_environment(parent)?;
            Ok(None)
        }
        _ => {
            // Keep the original command prefix for argument-restricted sudoers entries such
            // as `hab studio *`. Strip only our private trailing pair before CLI parsing.
            let trailer = args.len()
                              .checked_sub(2)
                              .filter(|position| *position > 0 && args[*position] == RECEIVE_ARG);
            if let Some(position) = trailer {
                let command = &args[1..position];
                if !(command.first().is_some_and(|arg| arg == "studio")
                     || (command.first().is_some_and(|arg| arg == "pkg")
                         && command.get(1).is_some_and(|arg| arg == "build")))
                {
                    return Err(invalid("Invalid elevated Studio invocation"));
                }
                let environment = receive_environment(Path::new(&args[position + 1]))?;
                let mut args = args;
                args.truncate(position);
                Ok(Some(Invocation { args, environment }))
            } else if args.iter().any(|arg| arg == RECEIVE_ARG) {
                Err(invalid("Invalid Studio environment argument position"))
            } else {
                Ok(Some(Invocation { args,
                                     environment: Vec::new() }))
            }
        }
    }
}

pub fn sudo_args(executable: PathBuf,
                 command: impl IntoIterator<Item = OsString>,
                 socket: &Path)
                 -> Vec<OsString> {
    let mut args = vec!["-p".into(),
                        "[sudo hab-studio] password for %u: ".into(),
                        executable.into_os_string()];
    args.extend(command);
    args.push(RECEIVE_ARG.into());
    args.push(socket.into());
    args
}

/// Own the helper until the original hab successfully execs sudo. On an exec/startup failure,
/// terminate and reap it instead of leaving a process holding the caller's environment behind.
pub struct EnvironmentServer {
    child:       Child,
    socket_path: PathBuf,
}

impl EnvironmentServer {
    pub fn socket_path(&self) -> &Path { &self.socket_path }
}

impl Drop for EnvironmentServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !self.socket_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.socket_path);
            if let Some(directory) = self.socket_path.parent() {
                let _ = fs::remove_dir(directory);
            }
        }
    }
}

pub fn start_server() -> io::Result<EnvironmentServer> {
    let child = Command::new(env::current_exe()?).arg(SERVE_ARG)
                                                 .arg(std::process::id().to_string())
                                                 // Let sudo handle terminal signals; the helper
                                                 // observes parent exit and cleans up afterward.
                                                 .process_group(0)
                                                 .stdin(Stdio::null())
                                                 .stdout(Stdio::piped())
                                                 .spawn()?;
    let mut server = EnvironmentServer { child,
                                         socket_path: PathBuf::new() };
    let mut ready = server.child.stdout.take().expect("helper stdout is piped");
    let path = read_frame(&mut ready, 1024)?;
    server.socket_path = PathBuf::from(OsString::from_vec(path));
    validate_socket_path(&server.socket_path, unsafe { libc::geteuid() })?;
    Ok(server)
}

fn serve_environment(parent: libc::pid_t) -> io::Result<()> {
    if unsafe { libc::getppid() } != parent {
        return Ok(());
    }
    // Keep the path short enough for macOS sockaddr_un, including when TMPDIR is a long path.
    let directory = tempfile::Builder::new().prefix("hab-studio-env-")
                                            .tempdir_in("/tmp")?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
    let path = directory.path().join("env");
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let environment =
        encode_environment(env::vars_os().filter(|(key, value)| transferable(key, value)))?;
    // exec does not change the parent's PID. If sudo fails or is cancelled before connecting,
    // reparenting tells us to remove the socket and exit without imposing a password timeout.
    {
        let mut ready = io::stdout().lock();
        write_frame(&mut ready, path.as_os_str().as_bytes())?;
        ready.flush()?;
    }
    loop {
        if unsafe { libc::getppid() } != parent {
            return Ok(());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                // Other processes owned by the caller must not be able to retrieve secrets.
                if require_peer(&stream, 0).is_err() {
                    continue;
                }
                stream.set_nonblocking(false)?;
                stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
                write_frame(&mut stream, &environment)?;
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn receive_environment(path: &Path) -> io::Result<Environment> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(denied("Only an elevated Studio can receive the caller's environment"));
    }
    // Read sudo's original caller identity before restoring any caller-provided variables.
    let uid = env::var("SUDO_UID").ok()
                                  .and_then(|value| value.parse::<libc::uid_t>().ok())
                                  .ok_or_else(|| denied("Missing sudo caller identity"))?;
    validate_socket_path(path, uid)?;
    let mut stream = UnixStream::connect(path)?;
    require_peer(&stream, uid)?;
    stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    // Authentication proves who sent the environment, not that every value is safe to restore
    // in a privileged process. Enforce policy here even if a caller replaces the helper.
    Ok(decode_environment(&read_frame(&mut stream, MAX_ENVIRONMENT)?)?.into_iter()
                                                                      .filter(|(key, value)| {
                                                                          transferable(key, value)
                                                                      })
                                                                      .collect())
}

/// Built-in transfer policy: retain ordinary application variables, but never reintroduce
/// loader paths/options, shell initialization, exported functions, interpreter startup hooks,
/// or caller-selected host executables/package roots. Keep sudo's authorized values instead.
/// Loader/shell categories follow sudo's default env_delete policy; application executable
/// selectors and sudo's own metadata are additionally protected here:
/// https://github.com/sudo-project/sudo/blob/main/plugins/sudoers/env.c
/// This deliberately does not claim to reproduce a host's configurable sudoers policy.
fn transferable(key: &OsStr, value: &OsStr) -> bool {
    const PREFIXES: &[&[u8]] = &[b"LD_",
                                 b"DYLD_",
                                 b"__XPC_DYLD_",
                                 b"_RLD",
                                 b"LDR_",
                                 b"BASH_",
                                 b"GIT_CONFIG_",
                                 b"KRB5_CONFIG",
                                 b"SUDO_"];
    const NAMES: &[&[u8]] = &[b"LIBPATH",
                              b"SHLIB_PATH",
                              b"GLIBC_TUNABLES",
                              b"GCONV_PATH",
                              b"IFS",
                              b"CDPATH",
                              b"ENV",
                              b"SHELLOPTS",
                              b"BASHOPTS",
                              b"PS4",
                              b"PROMPT_COMMAND",
                              b"GLOBIGNORE",
                              b"FPATH",
                              b"NULLCMD",
                              b"READNULLCMD",
                              b"ZDOTDIR",
                              b"TMPPREFIX",
                              b"LOCALDOMAIN",
                              b"RES_OPTIONS",
                              b"HOSTALIASES",
                              b"NLSPATH",
                              b"PATH_LOCALE",
                              b"LOCPATH",
                              b"TERMINFO",
                              b"TERMINFO_DIRS",
                              b"TERMPATH",
                              b"TERMCAP",
                              b"KRB5_KTNAME",
                              b"AUTHSTATE",
                              b"VAR_ACE",
                              b"USR_ACE",
                              b"DLC_ACE",
                              b"JAVA_TOOL_OPTIONS",
                              b"_JAVA_OPTIONS",
                              b"JDK_JAVA_OPTIONS",
                              b"CLASSPATH",
                              b"PERLIO_DEBUG",
                              b"PERLLIB",
                              b"PERL5LIB",
                              b"PERL5OPT",
                              b"PERL5DB",
                              b"PYTHONHOME",
                              b"PYTHONPATH",
                              b"PYTHONINSPECT",
                              b"PYTHONUSERBASE",
                              b"PYTHONSTARTUP",
                              b"RUBYLIB",
                              b"RUBYOPT",
                              b"NODE_OPTIONS",
                              b"NODE_PATH",
                              b"GIT_SSH_COMMAND",
                              b"PATH",
                              b"FS_ROOT",
                              b"HAB_ROOT_PATH",
                              b"HAB_INTERPRETER_IDENT"];
    let key = key.as_bytes();
    !PREFIXES.iter().any(|prefix| key.starts_with(prefix))
    && !NAMES.contains(&key)
    && !(key.starts_with(b"HAB_") && key.ends_with(b"_BINARY"))
    && !value.as_bytes().starts_with(b"()")
}

fn validate_socket_path(path: &Path, uid: libc::uid_t) -> io::Result<()> {
    let parent = path.parent()
                     .ok_or_else(|| invalid("Invalid Studio environment socket path"))?;
    let directory = fs::symlink_metadata(parent)?;
    let socket = fs::symlink_metadata(path)?;
    if !directory.is_dir()
       || directory.uid() != uid
       || directory.mode() & 0o077 != 0
       || !socket.file_type().is_socket()
       || socket.uid() != uid
       || socket.mode() & 0o077 != 0
    {
        return Err(denied("Studio environment socket is not private to the sudo caller"));
    }
    Ok(())
}

fn require_peer(stream: &UnixStream, expected: libc::uid_t) -> io::Result<()> {
    if peer_uid(stream)? == expected {
        Ok(())
    } else {
        Err(denied("Studio environment socket peer has an unexpected identity"))
    }
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(stream.as_raw_fd(),
                         libc::SOL_SOCKET,
                         libc::SO_PEERCRED,
                         (&mut credentials as *mut libc::ucred).cast(),
                         &mut length)
    };
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(credentials.uid)
    }
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut uid = 0;
    let mut gid = 0;
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(uid)
    }
}

fn encode_environment(environment: impl IntoIterator<Item = (OsString, OsString)>)
                      -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for (key, value) in environment {
        let key = key.as_os_str().as_bytes();
        let value = value.as_os_str().as_bytes();
        if key.is_empty() || key.contains(&b'=') || key.contains(&0) || value.contains(&0) {
            return Err(invalid("Invalid Studio environment entry"));
        }
        if bytes.len() + key.len() + value.len() + 2 > MAX_ENVIRONMENT {
            return Err(invalid("Studio environment exceeds the transfer limit"));
        }
        bytes.extend_from_slice(key);
        bytes.push(b'=');
        bytes.extend_from_slice(value);
        bytes.push(0);
    }
    Ok(bytes)
}

fn decode_environment(bytes: &[u8]) -> io::Result<Environment> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.last() != Some(&0) {
        return Err(invalid("Incomplete Studio environment entry"));
    }
    bytes[..bytes.len() - 1].split(|byte| *byte == 0)
                            .map(|entry| {
                                let separator =
                                    entry.iter()
                                         .position(|byte| *byte == b'=')
                                         .filter(|position| *position > 0)
                                         .ok_or_else(|| {
                                             invalid("Invalid Studio environment entry")
                                         })?;
                                Ok((OsStr::from_bytes(&entry[..separator]).to_owned(),
                                    OsStr::from_bytes(&entry[separator + 1..]).to_owned()))
                            })
                            .collect()
}

fn write_frame(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(MAGIC)?;
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(bytes)
}

fn read_frame(reader: &mut impl Read, maximum: usize) -> io::Result<Vec<u8>> {
    let mut magic = [0; 8];
    reader.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("Invalid Studio environment protocol"));
    }
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > maximum {
        return Err(invalid("Studio environment message exceeds the transfer limit"));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_environment_round_trips_without_unicode_or_shell_interpretation() {
        let environment = vec![("HAB_AUTH_TOKEN".into(), "a secret".into()),
                               ("unrelated_variable".into(), "a=b\n'$HOME'".into()),
                               ("PATH".into(), "/custom/bin:/usr/bin".into()),
                               ("EMPTY".into(), "".into()),
                               (OsString::from_vec(b"KEY_\xff".to_vec()),
                                OsString::from_vec(b"value_\xfe".to_vec()))];
        let encoded = encode_environment(environment.clone()).unwrap();
        assert_eq!(decode_environment(&encoded).unwrap(), environment);
        assert!(decode_environment(&encode_environment(Vec::new()).unwrap()).unwrap()
                                                                            .is_empty());
    }

    #[test]
    fn malformed_entries_and_frames_are_rejected() {
        for bytes in [b"KEY=value".as_slice(),
                      b"=value\0",
                      b"KEY\0",
                      b"KEY=value\0\0"]
        {
            assert!(decode_environment(bytes).is_err());
        }
        assert!(encode_environment([("INVALID=KEY".into(), "value".into())]).is_err());
        assert!(encode_environment([("KEY".into(), OsString::from_vec(b"a\0b".to_vec()))]).is_err());
        let mut frame = Vec::new();
        write_frame(&mut frame, b"secret").unwrap();
        assert!(read_frame(&mut &frame[..], 5).is_err());
        assert!(read_frame(&mut &frame[..frame.len() - 1], 100).is_err());
        frame[0] = 0;
        assert!(read_frame(&mut &frame[..], 100).is_err());
    }

    #[test]
    fn socket_peer_identity_is_checked() {
        let (sender, _) = UnixStream::pair().unwrap();
        let uid = unsafe { libc::geteuid() };
        assert!(require_peer(&sender, uid).is_ok());
        assert_eq!(require_peer(&sender, uid.wrapping_add(1)).unwrap_err()
                                                             .kind(),
                   io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn socket_directory_must_be_private_and_owned_by_the_caller() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path().join("env");
        let _listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let uid = unsafe { libc::geteuid() };
        assert!(validate_socket_path(&socket, uid).is_ok());
        assert!(validate_socket_path(&socket, uid.wrapping_add(1)).is_err());
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(validate_socket_path(&socket, uid).is_err());
    }

    #[test]
    fn socket_cannot_be_a_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("env");
        let _listener = UnixListener::bind(&socket).unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        assert!(validate_socket_path(&link, unsafe { libc::geteuid() }).is_err());
    }

    #[test]
    fn internal_entrypoint_rejects_non_studio_commands() {
        let args = ["hab",
                    "pkg",
                    "install",
                    "chef/hab",
                    RECEIVE_ARG,
                    "/unused/socket"];
        assert!(prepare(args.map(OsString::from).to_vec()).is_err());
        let args = ["hab", RECEIVE_ARG];
        assert!(prepare(args.map(OsString::from).to_vec()).is_err());
    }

    #[test]
    fn transfer_policy_excludes_code_loading_and_shell_startup_controls() {
        for key in ["LD_PRELOAD",
                    "LD_LIBRARY_PATH",
                    "LD_AUDIT",
                    "DYLD_INSERT_LIBRARIES",
                    "__XPC_DYLD_LIBRARY_PATH",
                    "_RLD_LIST",
                    "LDR_PRELOAD",
                    "LIBPATH",
                    "SHLIB_PATH",
                    "GLIBC_TUNABLES",
                    "GCONV_PATH",
                    "ENV",
                    "BASH_ENV",
                    "BASH_FUNC_attack%%",
                    "SHELLOPTS",
                    "BASHOPTS",
                    "IFS",
                    "PS4",
                    "PROMPT_COMMAND",
                    "ZDOTDIR",
                    "PYTHONPATH",
                    "PERL5OPT",
                    "RUBYOPT",
                    "NODE_OPTIONS",
                    "JAVA_TOOL_OPTIONS",
                    "GIT_CONFIG_COUNT",
                    "SUDO_UID"]
        {
            assert!(!transferable(OsStr::new(key), OsStr::new("caller value")),
                    "{key}");
        }
        assert!(!transferable(OsStr::from_bytes(b"LD_\xff"), OsStr::new("value")));
        assert!(!transferable(OsStr::new("function_name"), OsStr::new("() { command; }")));
        for key in ["HAB_ORIGIN",
                    "HAB_AUTH_TOKEN",
                    "ARTIFACT_PATH",
                    "CERT_PATH",
                    "SSL_CERT_FILE",
                    "http_proxy",
                    "unrelated_variable"]
        {
            assert!(transferable(OsStr::new(key), OsStr::new("ordinary value")),
                    "{key}");
        }
        assert!(transferable(OsStr::new("ordinary"), OsStr::new("text with () inside")));
    }

    #[test]
    fn transfer_policy_rejects_host_executable_and_package_root_overrides() {
        for key in ["HAB_STUDIO_BINARY",
                    "HAB_SUP_BINARY",
                    "HAB_LAUNCH_BINARY",
                    "HAB_PKG_EXPORT_CONTAINER_BINARY",
                    "HAB_PKG_EXPORT_TAR_BINARY",
                    "HAB_FUTURE_TOOL_BINARY",
                    "HAB_INTERPRETER_IDENT",
                    "PATH",
                    "FS_ROOT",
                    "HAB_ROOT_PATH"]
        {
            assert!(!transferable(OsStr::new(key), OsStr::new("/caller/controlled")),
                    "{key}");
        }
        assert!(transferable(OsStr::new("HAB_ORIGIN"), OsStr::new("test")));
        assert!(transferable(OsStr::new("unrelated_variable"), OsStr::new("value")));
    }

    #[test]
    fn sudo_arguments_keep_existing_command_prefix_rules_matching() {
        for (command, pattern) in [(&["studio", "enter"][..], "/path/to/hab studio *"),
                                   (&["studio", "version"][..], "/path/to/hab studio version *"),
                                   (&["pkg", "build", "plan"][..], "/path/to/hab pkg build *")]
        {
            let args = sudo_args("/path/to/hab".into(),
                                 command.iter().map(OsString::from),
                                 Path::new("/tmp/socket"));
            let invoked = args[2..].iter()
                                   .map(|arg| arg.to_str().unwrap())
                                   .collect::<Vec<_>>()
                                   .join(" ");
            let pattern = std::ffi::CString::new(pattern).unwrap();
            let invoked = std::ffi::CString::new(invoked).unwrap();
            assert_eq!(unsafe { libc::fnmatch(pattern.as_ptr(), invoked.as_ptr(), 0) },
                       0);
            assert_eq!(args[args.len() - 2], RECEIVE_ARG);
            assert_eq!(args[args.len() - 1], "/tmp/socket");
        }
    }
}

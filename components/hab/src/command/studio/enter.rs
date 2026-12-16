use crate::{BLDR_URL_ENVVAR,
            ORIGIN_ENVVAR,
            REFRESH_CHANNEL_ENVVAR,
            common::ui::{UI,
                         UIWriter},
            error::{Error,
                    Result},
            hcore::{crypto::CACHE_KEY_PATH_ENV_VAR,
                    env as henv,
                    fs}};
use habitat_common::cli_config::CliConfig;
use habitat_core::{AUTH_TOKEN_ENVVAR,
                   package::target::PackageTarget};
use log::{debug,
          warn};
use same_file::is_same_file;
use std::{env,
          ffi::OsString,
          fs as stdfs,
          path::{Path,
                 PathBuf}};

pub const ARTIFACT_PATH_ENVVAR: &str = "ARTIFACT_PATH";
pub const CERT_PATH_ENVVAR: &str = "CERT_PATH";
pub const SSL_CERT_FILE_ENVVAR: &str = "SSL_CERT_FILE";
pub const STUDIO_HOST_ARCH_ENVVAR: &str = "HAB_STUDIO_SECRET_HAB_STUDIO_HOST_ARCH";

const STUDIO_PACKAGE_IDENT: &str = "chef/hab-studio";

#[derive(Clone, Copy)]
enum Sensitivity {
    PrintValue,
    NoPrintValue,
}

fn set_env_var_from_config(env_var: &str, config_val: Option<String>, sensitive: Sensitivity) {
    if henv::var(env_var).is_err()
       && let Some(val) = config_val
    {
        match sensitive {
            Sensitivity::NoPrintValue => {
                debug!("Setting {}=REDACTED (sensitive) via config file", env_var)
            }
            Sensitivity::PrintValue => debug!("Setting {}={} via config file", env_var, val),
        }
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { env::set_var(env_var, val) };
    }
}

//  Set the environment variable for the host architecture to be used in
//  hab studio.  It must be set outside of studio and passed in through
//  the environment variable defined in STUDIO_HOST_ARCH_ENVVAR.
fn set_arch_env_var() {
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe {
        env::set_var(STUDIO_HOST_ARCH_ENVVAR,
                     format!("{}", PackageTarget::active_target()))
    };
}

fn cache_ssl_cert_file(cert_file: &str, cert_cache_dir: &Path) -> Result<()> {
    let cert_path = Path::new(&cert_file);

    let cert_filename = match cert_path.file_name() {
        Some(cert_filename) => cert_filename,
        None => return Err(Error::CacheSslCertError(format!("{:?} is not a file", cert_file))),
    };
    let cache_file = cert_cache_dir.join(cert_filename);

    if cache_file.exists() && cert_path.exists() && is_same_file(&cache_file, cert_path)? {
        return Err(Error::CacheSslCertError("Source and destination certificate are the same \
                                             file"
                                                  .to_string()));
    }

    debug!("Caching SSL_CERT_FILE {:?} => {:?}", cert_file, cache_file);
    stdfs::copy(cert_file, &cache_file)?;

    Ok(())
}

pub async fn start(ui: &mut UI, args: &[OsString]) -> Result<()> {
    let config = CliConfig::load()?;

    set_env_var_from_config(AUTH_TOKEN_ENVVAR,
                            config.auth_token,
                            Sensitivity::NoPrintValue);
    set_env_var_from_config(BLDR_URL_ENVVAR, config.bldr_url, Sensitivity::PrintValue);
    set_env_var_from_config(ORIGIN_ENVVAR,
                            config.origin.map(|o| o.to_string()),
                            Sensitivity::PrintValue);
    set_env_var_from_config(REFRESH_CHANNEL_ENVVAR,
                            config.refresh_channel,
                            Sensitivity::PrintValue);

    set_arch_env_var();

    if config.ctl_secret.is_some() {
        ui.warn("Your Supervisor CtlGateway secret is not being copied to the Studio \
                 environment because the Studio's Supervisor is local. If you wish to contact a \
                 remote Supervisor from the Studio, please set the HAB_CTL_SECRET variable with \
                 your secret.")?;
    }

    if henv::var(CACHE_KEY_PATH_ENV_VAR).is_err() {
        let path = &*fs::CACHE_KEY_PATH;
        debug!("Setting {}={}", CACHE_KEY_PATH_ENV_VAR, path.display());
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { env::set_var(CACHE_KEY_PATH_ENV_VAR, path) };
    };

    let artifact_path = match henv::var(ARTIFACT_PATH_ENVVAR) {
        Ok(p) => PathBuf::from(p),
        Err(_) => {
            let path = fs::cache_artifact_path(None::<&str>);
            debug!("Setting {}={}", ARTIFACT_PATH_ENVVAR, path.display());
            // TODO: Audit that the environment access only happens in single-threaded code.
            unsafe { env::set_var(ARTIFACT_PATH_ENVVAR, &path) };
            path
        }
    };
    if !artifact_path.is_dir() {
        debug!("Creating artifact_path at: {}", artifact_path.display());
        stdfs::create_dir_all(&artifact_path)?;
    }

    let ssl_path = match henv::var(CERT_PATH_ENVVAR) {
        Ok(p) => PathBuf::from(p),
        Err(_) => {
            let path = fs::cache_ssl_path(None::<&str>);
            debug!("Setting {}={}", CERT_PATH_ENVVAR, path.display());
            // TODO: Audit that the environment access only happens in single-threaded code.
            unsafe { env::set_var(CERT_PATH_ENVVAR, &path) };
            path
        }
    };
    if !ssl_path.is_dir() {
        debug!("Creating ssl_path at: {}", ssl_path.display());
        stdfs::create_dir_all(&ssl_path)?;
    }

    if let Ok(ssl_cert_file) = env::var(SSL_CERT_FILE_ENVVAR)
       && let Err(err) = cache_ssl_cert_file(&ssl_cert_file, &ssl_path)
    {
        warn!("Unable to cache SSL_CERT_FILE: {}", err);
    }

    inner::start(ui, args).await
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod inner {
    use crate::{VERSION,
                command::studio::{docker,
                                  native},
                common::ui::{UI,
                             UIWriter},
                error::{Error,
                        Result},
                exec};
    use habitat_core::{crypto::init,
                       env as henv,
                       fs::{am_i_root,
                            find_command},
                       os::process,
                       package::{PackageIdent,
                                 PackageInstall},
                       users};
    use log::debug;
    use std::{collections::BTreeSet,
              env,
              ffi::OsString,
              path::PathBuf,
              str::FromStr};

    const SUDO_CMD: &str = "sudo";
    const STUDIO_CMD: &str = "hab-studio";
    const STUDIO_CMD_ENVVAR: &str = "HAB_STUDIO_BINARY";

    pub async fn start(ui: &mut UI, args: &[OsString]) -> Result<()> {
        if is_native_studio(args) {
            rerun_with_sudo_if_needed(ui, args, true)?;
            native::start_native_studio(ui, args)
        } else {
            rerun_with_sudo_if_needed(ui, args, false)?;
            if is_docker_studio(args) {
                docker::start_docker_studio(ui, args)
            } else {
                let command = match henv::var(STUDIO_CMD_ENVVAR) {
                    Ok(command) => PathBuf::from(command),
                    Err(_) => {
                        init()?;
                        let version: Vec<&str> = VERSION.split('/').collect();
                        let ident = PackageIdent::from_str(&format!("{}/{}",
                                                                    super::STUDIO_PACKAGE_IDENT,
                                                                    version[0]))?;
                        let command = exec::command_from_min_pkg(ui, STUDIO_CMD, &ident).await?;
                        // This is a duplicate of the code in `hab pkg exec` and
                        // should be refactored as part of or after:
                        // https://github.com/habitat-sh/habitat/issues/6633
                        // https://github.com/habitat-sh/habitat/issues/6634
                        let pkg_install = PackageInstall::load(&ident, None)?;
                        let cmd_env = pkg_install.environment_for_command()?;
                        for (key, value) in cmd_env.into_iter() {
                            debug!("Setting: {}='{}'", key, value);
                            // TODO: Audit that the environment access only happens in
                            // single-threaded code.
                            unsafe { env::set_var(key, value) };
                        }

                        let mut display_args = STUDIO_CMD.to_string();
                        for arg in args {
                            display_args.push(' ');
                            display_args.push_str(arg.to_string_lossy().as_ref());
                        }
                        debug!("Running: {}", display_args);

                        command
                    }
                };
                if let Some(cmd) = find_command(command.to_string_lossy().as_ref()) {
                    process::become_command(cmd, args)?;
                    Ok(())
                } else {
                    Err(Error::ExecCommandNotFound(command))
                }
            }
        }
    }

    fn is_docker_studio(args: &[OsString]) -> bool {
        for arg in args.iter() {
            let str_arg = arg.to_string_lossy();
            if str_arg == "-D" {
                return true;
            }
        }
        false
    }

    fn is_native_studio(args: &[OsString]) -> bool {
        for arg in args.iter() {
            let str_arg = arg.to_string_lossy();
            if str_arg == "-N" {
                return true;
            }
        }
        false
    }

    fn has_docker_group() -> Result<bool> {
        let current_user = users::get_current_username()?.unwrap();
        let docker_members = users::get_members_by_groupname("docker")?;
        Ok(docker_members.is_some_and(|d| d.contains(&current_user)))
    }

    // Non-HAB variables read by Studio setup/build scripts, the HTTP client, and Docker.
    // Keep host loader/shell controls, HOME, and unrelated application variables out of the list.
    const STUDIO_ENVIRONMENT: &[&str] = &[super::ARTIFACT_PATH_ENVVAR,
                                          super::CERT_PATH_ENVVAR,
                                          super::SSL_CERT_FILE_ENVVAR,
                                          "BUILD_PKG_TARGET",
                                          "DEBUG",
                                          "DO_CHECK",
                                          "NO_INSTALL_DEPS",
                                          "NO_ARTIFACT_PATH",
                                          "NO_CERT_PATH",
                                          "NO_SRC_PATH",
                                          "SRC_PATH",
                                          "STUDIO_TYPE",
                                          "NO_MOUNT",
                                          "QUIET",
                                          "VERBOSE",
                                          "RUST_LOG",
                                          "TERM",
                                          "http_proxy",
                                          "https_proxy",
                                          "no_proxy",
                                          "all_proxy",
                                          "HTTP_PROXY",
                                          "HTTPS_PROXY",
                                          "NO_PROXY",
                                          "ALL_PROXY",
                                          "DOCKER_HOST",
                                          "DOCKER_CONTEXT",
                                          "DOCKER_CONFIG",
                                          "DOCKER_CERT_PATH",
                                          "DOCKER_TLS_VERIFY",
                                          "DOCKER_API_VERSION",
                                          "DOCKER_DEFAULT_PLATFORM",
                                          "SSH_AUTH_SOCK"];

    fn sudo_args(environment: impl IntoIterator<Item = (OsString, OsString)>,
                 command: impl IntoIterator<Item = OsString>,
                 preserve_path: bool)
                 -> Vec<OsString> {
        let mut names = BTreeSet::new();
        for (key, _) in environment {
            let Some(name) = key.to_str() else { continue };
            // A name must not inject commas or sudoers glob patterns into the preserve list.
            // Values stay in the inherited environment, including non-UTF-8 values.
            if name.is_empty()
               || !name.bytes()
                       .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                continue;
            }
            if name.starts_with("HAB_")
               || STUDIO_ENVIRONMENT.contains(&name)
               || (preserve_path && name == "PATH")
            {
                names.insert(name.to_owned());
            }
        }

        let mut args = vec!["-p".into(), "[sudo hab-studio] password for %u: ".into()];
        if !names.is_empty() {
            args.push(format!("--preserve-env={}",
                              names.into_iter().collect::<Vec<_>>().join(",")).into());
        }
        args.extend(command);
        args
    }

    fn rerun_with_sudo_if_needed(ui: &mut UI,
                                 args: &[OsString],
                                 preserve_path: bool)
                                 -> Result<()> {
        // If I have root permissions or if I am executing a docker studio
        // and have the appropriate group - early return, we are done.
        if am_i_root() || (is_docker_studio(args) && has_docker_group()?) {
            return Ok(());
        }

        // Otherwise we will try to re-run this program using `sudo`
        match find_command(SUDO_CMD) {
            Some(sudo_prog) => {
                let command = std::iter::once(env::current_exe()?.into_os_string())
                                       .chain(env::args_os().skip(1));
                let args = sudo_args(env::vars_os(), command, preserve_path);
                process::become_command(sudo_prog, &args)?;
                Ok(())
            }
            None => {
                ui.warn(format!("Could not find the `{}' command, is it in your PATH?",
                                SUDO_CMD))?;
                ui.warn("Running Habitat Studio requires root or administrator privileges. \
                         Please retry this command as a super user or use a privilege-granting \
                         facility such as sudo.")?;
                ui.br()?;
                Err(Error::RootRequired)
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::sudo_args;
        use std::{ffi::OsString,
                  os::unix::ffi::OsStringExt};

        fn environment(entries: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
            entries.iter()
                   .map(|(key, value)| ((*key).into(), (*value).into()))
                   .collect()
        }

        #[test]
        fn preserves_present_studio_variables_by_name_without_exposing_values() {
            let mut env = environment(&[("HAB_ORIGIN", "origin"),
                                        ("HAB_AUTH_TOKEN", "secret token"),
                                        ("HAB_STUDIO_SECRET_custom", "a=b\n'$HOME'"),
                                        ("HAB_STUDIO_SECRET_TOOL_BINARY", "/studio/tool"),
                                        ("ARTIFACT_PATH", "/artifacts"),
                                        ("BUILD_PKG_TARGET", "aarch64-linux"),
                                        ("CERT_PATH", "/certs"),
                                        ("SSL_CERT_FILE", "/certs/custom.pem"),
                                        ("DO_CHECK", "1"),
                                        ("NO_INSTALL_DEPS", "1"),
                                        ("NO_SRC_PATH", "1"),
                                        ("SRC_PATH", "/caller/source"),
                                        ("STUDIO_TYPE", "stage1"),
                                        ("NO_MOUNT", "1"),
                                        ("QUIET", "1"),
                                        ("VERBOSE", "1"),
                                        ("http_proxy", "http://proxy"),
                                        ("no_proxy", "localhost"),
                                        ("DOCKER_HOST", "unix:///docker.sock"),
                                        ("PATH", "/caller/bin"),
                                        ("HOME", "/caller/home"),
                                        ("unrelated_variable", "unrelated"),
                                        ("hab_lowercase", "ignored")]);
            env.push(("HAB_BINARY_VALUE".into(), OsString::from_vec(b"value_\xff".to_vec())));
            let args =
                sudo_args(env,
                          ["/path to/hab", "studio", "run", "echo hello"].map(OsString::from),
                          false);
            assert_eq!(args,
                       ["-p",
                        "[sudo hab-studio] password for %u: ",
                        "--preserve-env=ARTIFACT_PATH,BUILD_PKG_TARGET,CERT_PATH,DOCKER_HOST,\
                         DO_CHECK,HAB_AUTH_TOKEN,HAB_BINARY_VALUE,HAB_ORIGIN,\
                         HAB_STUDIO_SECRET_TOOL_BINARY,HAB_STUDIO_SECRET_custom,NO_INSTALL_DEPS,\
                         NO_MOUNT,NO_SRC_PATH,QUIET,SRC_PATH,SSL_CERT_FILE,STUDIO_TYPE,VERBOSE,\
                         http_proxy,no_proxy",
                        "/path to/hab",
                        "studio",
                        "run",
                        "echo hello"].map(OsString::from));
        }

        #[test]
        fn preserves_path_only_for_native_builds_and_only_when_present() {
            let env = environment(&[("PATH", "/caller/bin"), ("HAB_ORIGIN", "origin")]);
            let command = ["hab", "pkg", "build", "-N", "plan"].map(OsString::from);
            let ordinary = sudo_args(env.clone(), command.clone(), false);
            let native = sudo_args(env, command, true);
            assert_eq!(ordinary[2], "--preserve-env=HAB_ORIGIN");
            assert_eq!(native[2], "--preserve-env=HAB_ORIGIN,PATH");
            let absent = sudo_args(environment(&[("HAB_ORIGIN", "origin")]),
                                   ["hab".into()],
                                   true);
            assert_eq!(absent[2], "--preserve-env=HAB_ORIGIN");
        }

        #[test]
        fn requests_habitat_overrides_for_sudo_to_authorize() {
            let env = environment(&[("HAB_STUDIO_BINARY", "/caller/studio"),
                                    ("HAB_BIN", "/caller/hab"),
                                    ("HAB_SUP_BINARY", "/caller/sup"),
                                    ("HAB_LAUNCH_BINARY", "/caller/launcher"),
                                    ("HAB_PKG_EXPORT_TAR_BINARY", "/caller/exporter"),
                                    ("HAB_ROOT_PATH", "/caller/packages"),
                                    ("HAB_INTERPRETER_IDENT", "caller/bash")]);
            let args = sudo_args(env, ["hab", "studio", "version"].map(OsString::from), false);
            assert_eq!(args,
                       ["-p",
                        "[sudo hab-studio] password for %u: ",
                        "--preserve-env=HAB_BIN,HAB_INTERPRETER_IDENT,HAB_LAUNCH_BINARY,\
                         HAB_PKG_EXPORT_TAR_BINARY,HAB_ROOT_PATH,HAB_STUDIO_BINARY,\
                         HAB_SUP_BINARY",
                        "hab",
                        "studio",
                        "version"].map(OsString::from));
        }

        #[test]
        fn excludes_unrelated_controls_and_unsafe_names() {
            let mut env = environment(&[("FS_ROOT", "/caller/root"),
                                        ("LD_PRELOAD", "/caller/library"),
                                        ("BASH_ENV", "/caller/startup"),
                                        ("SUDO_UID", "0"),
                                        ("HAB_FAKE,HAB_STUDIO_BINARY", "injection"),
                                        ("HAB_*", "glob injection"),
                                        ("HAB_BAD\nNAME", "newline"),
                                        ("HAB_KEY=value", "assignment")]);
            env.push((OsString::from_vec(b"HAB_\xff".to_vec()), "invalid name".into()));
            let args = sudo_args(env, ["hab", "studio", "version"].map(OsString::from), false);
            assert_eq!(args,
                       ["-p",
                        "[sudo hab-studio] password for %u: ",
                        "hab",
                        "studio",
                        "version"].map(OsString::from));
        }

        #[test]
        fn an_empty_selection_never_requests_blanket_preservation() {
            let args = sudo_args(Vec::new(), ["hab".into()], true);
            assert_eq!(args,
                       ["-p", "[sudo hab-studio] password for %u: ", "hab"].map(OsString::from));
        }
    }
}

#[cfg(target_os = "windows")]
mod inner {
    use crate::{VERSION,
                command::studio::docker,
                common::ui::UI,
                error::{Error,
                        Result},
                exec,
                hcore::{crypto::init,
                        fs::find_command,
                        os::process,
                        package::PackageIdent}};
    use std::{ffi::OsString,
              str::FromStr};

    pub async fn start(_ui: &mut UI, args: &[OsString]) -> Result<()> {
        if is_windows_studio(args) {
            start_windows_studio(_ui, args).await
        } else {
            docker::start_docker_studio(_ui, args)
        }
    }

    pub async fn start_windows_studio(ui: &mut UI, args: &[OsString]) -> Result<()> {
        init()?;
        let version: Vec<&str> = VERSION.split('/').collect();
        let ident =
            PackageIdent::from_str(&format!("{}/{}", super::STUDIO_PACKAGE_IDENT, version[0]))?;
        let pwsh_command = exec::command_from_min_pkg(ui, "pwsh.exe", &ident).await?;
        let studio_command = exec::command_from_min_pkg(ui, "hab-studio.ps1", &ident).await?;

        let mut cmd_args: Vec<OsString> = vec!["-NoProfile",
                                               "-ExecutionPolicy",
                                               "bypass",
                                               "-NoLogo",
                                               "-File"].into_iter()
                                                       .map(Into::into)
                                                       .collect();
        if let Some(cmd) = find_command(&studio_command) {
            cmd_args.push(cmd.into());
        } else {
            return Err(Error::ExecCommandNotFound(studio_command));
        }
        cmd_args.extend_from_slice(args);

        if let Some(cmd) = find_command(&pwsh_command) {
            // we need to disable the default ctrlc handler for this process (hab)
            // otherwise when a ctrlc is emitted in the studio, this process will
            // also respond to ctrlc which results in odd stdin/out behavior and
            // forces the user to close the console window entirely
            ctrlc::set_handler(move || {})?;
            process::become_command(cmd, &cmd_args)?;
        } else {
            return Err(Error::ExecCommandNotFound(pwsh_command));
        }
        Ok(())
    }

    fn is_windows_studio(args: &[OsString]) -> bool {
        if cfg!(not(target_os = "windows")) {
            return false;
        }

        for arg in args.iter() {
            let str_arg = arg.to_string_lossy();
            if str_arg == "-D" {
                return false;
            }
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::cache_ssl_cert_file;
    use std::fs::File;
    use tempfile::TempDir;

    #[test]
    fn cache_ssl_cert_file_caches_file() -> std::io::Result<()> {
        let cert_name = "ssl-test-cert.pem";
        let cert_cache_dir = TempDir::new()?.keep();
        let ssl_cert_dir = TempDir::new()?;
        let ssl_cert_filepath = ssl_cert_dir.path().join(cert_name);
        File::create(&ssl_cert_filepath)?;

        cache_ssl_cert_file(ssl_cert_filepath.to_str().unwrap(), &cert_cache_dir).unwrap();
        assert!(cert_cache_dir.join(cert_name).exists());

        Ok(())
    }

    #[test]
    fn cache_ssl_cert_file_replaces_already_cached() -> std::io::Result<()> {
        let cert_name = "ssl-test-cert.pem";

        let cert_cache_dir = TempDir::new()?.keep();
        let cached_cert = cert_cache_dir.join(cert_name);
        File::create(&cached_cert)?;

        let ssl_cert_dir = TempDir::new()?;
        let ssl_cert_filepath = ssl_cert_dir.path().join(cert_name);
        std::fs::write(&ssl_cert_filepath, "new cert from environment")?;

        cache_ssl_cert_file(ssl_cert_filepath.to_str().unwrap(), &cert_cache_dir).unwrap();

        let contents = std::fs::read_to_string(&cached_cert)?;

        assert_eq!(contents, "new cert from environment");

        Ok(())
    }
    #[test]
    fn cache_ssl_cert_file_invalid_file() -> std::io::Result<()> {
        let cert_cache_dir = TempDir::new()?.keep();

        let non_existant_file_name = "i_shouldnt_exist";
        let non_existant_file = TempDir::new()?.path().join(non_existant_file_name);

        assert!(cache_ssl_cert_file(non_existant_file.to_str().unwrap(), &cert_cache_dir).is_err());

        Ok(())
    }

    #[test]
    fn cache_ssl_cert_file_cert_file_is_dir() -> std::io::Result<()> {
        let cert_cache_dir = TempDir::new()?.keep();
        let ssl_cert_dir = TempDir::new()?.keep();

        assert!(cache_ssl_cert_file(ssl_cert_dir.to_str().unwrap(), &cert_cache_dir).is_err());

        Ok(())
    }

    #[test]
    fn cache_ssl_cert_file_cert_file_is_cached_file() -> std::io::Result<()> {
        let cached_cert_dir = TempDir::new()?.keep();
        let cached_cert = cached_cert_dir.join("ssl-cert-file.pem");
        File::create(&cached_cert)?;

        assert!(cache_ssl_cert_file(cached_cert.to_str().unwrap(), &cached_cert_dir).is_err());

        Ok(())
    }

    #[test]
    fn cache_ssl_cert_file_is_empty_string() -> std::io::Result<()> {
        let cached_cert_dir = TempDir::new()?.keep();

        assert!(cache_ssl_cert_file("", &cached_cert_dir).is_err());

        Ok(())
    }
}

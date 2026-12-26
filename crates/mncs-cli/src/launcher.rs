//! Executable launch descriptors are trusted programs, like shell scripts.
//! Only run-launcher accepts one. Native applications cannot grant themselves
//! process replacement by returning a route through run-app or run-structured.
use super::{native_application_usage, run_native_application, NativeApplicationOptions};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    schema_version: String,
    descriptor: PathBuf,
    step_budget: u64,
    inspect_arguments: usize,
    routes: BTreeMap<String, Route>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    program: String,
    program_env: Option<String>,
    #[serde(default)]
    skip: usize,
    #[serde(default)]
    prefix: Vec<Argument>,
    default_argument: Option<Argument>,
    #[serde(default)]
    prepend_paths: BTreeMap<String, Vec<Location>>,
    #[serde(default)]
    default_paths: BTreeMap<String, Location>,
    unavailable: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Argument {
    Literal(String),
    Path(Location),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Location {
    relative: PathBuf,
    root_env: Option<String>,
    #[serde(default)]
    suffix: PathBuf,
    override_env: Option<String>,
}

fn variable(key: &Option<String>) -> Option<OsString> {
    key.as_ref()
        .and_then(env::var_os)
        .filter(|value| !value.is_empty())
}

impl Location {
    fn resolve(&self, base: &Path) -> PathBuf {
        if let Some(path) = variable(&self.override_env) {
            return path.into();
        }
        let root = variable(&self.root_env)
            .map(PathBuf::from)
            .unwrap_or_else(|| base.join(&self.relative));
        if self.suffix.as_os_str().is_empty() {
            root
        } else {
            root.join(&self.suffix)
        }
    }
}

impl Argument {
    fn resolve(&self, base: &Path) -> OsString {
        match self {
            Self::Literal(value) => value.into(),
            Self::Path(path) => path.resolve(base).into_os_string(),
        }
    }
}

#[derive(Debug)]
pub(super) struct Launcher {
    base: PathBuf,
    args: Vec<OsString>,
    routes: BTreeMap<String, Route>,
}

fn key_valid(key: &str) -> bool {
    !key.is_empty() && !key.contains(['=', '\0']) && key.len() <= 64
}

impl Launcher {
    fn command(&self, selection: &[u8]) -> Result<(Command, &Route), String> {
        let name = std::str::from_utf8(selection).map_err(|_| "non-text launcher route")?;
        let route = self.routes.get(name).ok_or("undeclared launcher route")?;
        let tail = self
            .args
            .get(route.skip..)
            .ok_or("launcher argument underflow")?;
        let program = match variable(&route.program_env) {
            Some(path) => PathBuf::from(path),
            None if route.program == "@self" => env::current_exe().map_err(|e| e.to_string())?,
            None if route.program.contains('/') => self.base.join(&route.program),
            None => PathBuf::from(&route.program),
        };
        let mut cmd = Command::new(program);
        cmd.args(route.prefix.iter().map(|arg| arg.resolve(&self.base)));
        if tail.is_empty() {
            if let Some(arg) = &route.default_argument {
                cmd.arg(arg.resolve(&self.base));
            }
        }
        cmd.args(tail);
        for (key, path) in &route.default_paths {
            if env::var_os(key).is_none_or(|value| value.is_empty()) {
                cmd.env(key, path.resolve(&self.base));
            }
        }
        for (key, paths) in &route.prepend_paths {
            let mut roots = Vec::new();
            for path in paths {
                if path
                    .root_env
                    .as_ref()
                    .and_then(env::var_os)
                    .is_some_and(|v| v.is_empty())
                {
                    continue;
                }
                let dir = path.resolve(&self.base);
                if dir.is_dir() {
                    roots.push(dir);
                }
            }
            if let Some(old) = env::var_os(key).filter(|v| !v.is_empty()) {
                roots.extend(env::split_paths(&old));
            }
            if !roots.is_empty() {
                cmd.env(key, env::join_paths(roots).map_err(|e| e.to_string())?);
            }
        }
        Ok((cmd, route))
    }

    pub(super) fn dispatch(&self, selection: &[u8]) -> ExitCode {
        let (mut command, route) = match self.command(selection) {
            Ok(value) => value,
            Err(reason) => return native_application_usage(&reason),
        };
        #[cfg(unix)]
        let error = {
            use std::os::unix::process::CommandExt;
            command.exec()
        };
        #[cfg(not(unix))]
        let error = match command.status() {
            Ok(status) => return ExitCode::from(status.code().unwrap_or(1) as u8),
            Err(error) => error,
        };
        eprintln!(
            "error: {}: {error}",
            route
                .unavailable
                .as_deref()
                .unwrap_or("launcher program unavailable")
        );
        ExitCode::from(2)
    }
}

fn load(path: &Path) -> Result<(PathBuf, Entry), String> {
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    let file = fs::File::open(&path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("expected regular launcher file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err("launcher is not executable".into());
        }
    }
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let mut parts = bytes.splitn(2, |c| *c == b'\n');
    let header = parts.next().unwrap_or_default();
    let data = parts.next().ok_or("missing launcher header")?;
    if bytes.len() > 65536 || !header.starts_with(b"#!") || !header.ends_with(b" run-launcher") {
        return Err("expected executable run-launcher descriptor within 64 KiB".into());
    }
    let entry: Entry = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    if entry.schema_version != "mncs.launcher/1"
        || entry.step_budget == 0
        || entry.inspect_arguments > 256
        || entry.descriptor.is_absolute()
        || entry.descriptor.as_os_str().is_empty()
        || entry.routes.is_empty()
        || entry.routes.len() > 64
        || entry.routes.iter().any(|(name, route)| {
            name.is_empty()
                || name.len() > 64
                || route.program.is_empty()
                || route.skip > entry.inspect_arguments
                || route.prefix.len() > 256
                || route.default_paths.keys().any(|k| !key_valid(k))
                || route
                    .prepend_paths
                    .keys()
                    .any(|k| !key_valid(k) || route.default_paths.contains_key(k))
        })
    {
        return Err("invalid launcher descriptor".into());
    }
    Ok((path.parent().unwrap().to_owned(), entry))
}

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let Some(path) = args.next() else {
        return native_application_usage("missing launcher");
    };
    let (base, entry) = match load(Path::new(&path)) {
        Ok(value) => value,
        Err(reason) => return native_application_usage(&reason),
    };
    let args: Vec<_> = args.collect();
    let inspected = args
        .iter()
        .take(entry.inspect_arguments)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    run_native_application(&NativeApplicationOptions {
        descriptor_path: Some(base.join(entry.descriptor)),
        application_arguments: inspected,
        step_budget: entry.step_budget,
        cache_enabled: true,
        launcher: Some(Launcher {
            base,
            args,
            routes: entry.routes,
        }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Launcher {
        let routes = serde_json::from_str(
            r#"{
          "choose": {"program":"./worker","skip":1,"prefix":["test"],
            "default_argument":{"relative":"../default.mncs"},
            "default_paths":{"MNCS_LAUNCHER_TEST_WORK":{"relative":"../state"}}}
        }"#,
        )
        .unwrap();
        Launcher {
            base: PathBuf::from("/package/bin"),
            args: vec!["sub".into()],
            routes,
        }
    }

    #[test]
    fn dispatch_is_literal_and_entry_relative() {
        let mut launcher = fixture();
        let (command, _) = launcher.command(b"choose").unwrap();
        assert_eq!(command.get_program(), "/package/bin/./worker");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["test", "/package/bin/../default.mncs"]
        );
        assert!(command
            .get_envs()
            .any(|(key, value)| key == "MNCS_LAUNCHER_TEST_WORK"
                && value == Some(std::ffi::OsStr::new("/package/bin/../state"))));
        launcher
            .args
            .extend(["--grant-process".into(), "$(echo no)".into(), "".into()]);
        let (command, _) = launcher.command(b"choose").unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["test", "--grant-process", "$(echo no)", ""]
        );
    }

    #[test]
    fn route_must_be_declared_and_have_enough_arguments() {
        let mut launcher = fixture();
        for name in [b"".as_slice(), b"choose\n", b"/bin/sh", &[255]] {
            assert!(launcher.command(name).is_err());
        }
        launcher.args.clear();
        assert!(launcher.command(b"choose").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn opaque_argument_tail_survives_dispatch() {
        use std::os::unix::ffi::OsStringExt;
        let mut launcher = fixture();
        let opaque = OsString::from_vec(vec![255; 4097]);
        launcher.args.push(opaque.clone());
        let (command, _) = launcher.command(b"choose").unwrap();
        assert_eq!(command.get_args().last(), Some(opaque.as_os_str()));
    }
}

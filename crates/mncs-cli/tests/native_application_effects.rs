use std::path::{Path, PathBuf};
use std::process::Command;

struct TemporaryDirectory(PathBuf);

impl TemporaryDirectory {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mncs-native-application-effects-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("create isolated application fixture");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn library_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../library")
}

fn application_descriptor(
    directory: &Path,
    application_identity: &str,
    module: &str,
    source: &str,
    required_capabilities: &[&str],
) -> PathBuf {
    let source_path = directory.join("application.mncs");
    let descriptor_path = directory.join("application.json");
    std::fs::write(&source_path, source).expect("write application source");
    let descriptor = serde_json::json!({
        "schema_version": "mncs.native-application/1",
        "application_identity": application_identity,
        "source": source_path,
        "module": module,
        "entry_function": "main",
        "profile": "0.19",
        "libraries": [library_dir()],
        "environment_keys": [],
        "required_capabilities": required_capabilities
    });
    std::fs::write(
        &descriptor_path,
        serde_json::to_vec(&descriptor).expect("serialize application descriptor"),
    )
    .expect("write application descriptor");
    descriptor_path
}

fn run_application(descriptor: &Path, extra: &[String]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mncs"));
    command.args([
        "run-app",
        descriptor.to_str().expect("UTF-8 descriptor path"),
    ]);
    command.args(extra);
    command.output().expect("run MNCS application")
}

fn host_read_application() -> &'static str {
    r#"mncs 0.19;
module test.native_application_host_read;

use mncs.std.application.v1 as app;

fn main(context: app.ApplicationContext) -> (result: app.ApplicationExit)
    capability note_reader
    effect host_read authorized_by note_reader
{
    let bytes: [byte; up_to 64] = host_read();
    return app.success(bytes);
}
"#
}

fn clock_application() -> &'static str {
    r#"mncs 0.19;
module test.native_application_clock_read;

use mncs.std.application.v1 as app;

fn main(context: app.ApplicationContext) -> (result: app.ApplicationExit)
    capability ticker
    effect clock_read authorized_by ticker
{
    let now: u64 = clock_read();
    return app.success(context.stdin);
}
"#
}

#[test]
fn run_app_delivers_only_the_explicit_bounded_host_read_grant() {
    let temporary = TemporaryDirectory::new();
    let descriptor = application_descriptor(
        temporary.path(),
        "test.native_application_host_read",
        "test.native_application_host_read",
        host_read_application(),
        &["note_reader"],
    );
    let granted_path = temporary.path().join("grant.txt");
    let granted_bytes = b"bounded-platform-fact\n";
    std::fs::write(&granted_path, granted_bytes).expect("write bounded grant fixture");

    let output = run_application(
        &descriptor,
        &[
            "--grant-read".to_owned(),
            format!("note_reader={}", granted_path.display()),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, granted_bytes);
}

#[test]
fn run_app_rejects_missing_host_read_authority_and_oversized_snapshots() {
    let temporary = TemporaryDirectory::new();
    let descriptor = application_descriptor(
        temporary.path(),
        "test.native_application_host_read",
        "test.native_application_host_read",
        host_read_application(),
        &["note_reader"],
    );

    let missing = run_application(&descriptor, &[]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr)
        .contains("missing explicit grants for: note_reader"));

    let oversized_path = temporary.path().join("oversized.txt");
    std::fs::write(&oversized_path, vec![b'x'; 65]).expect("write oversized grant fixture");
    let oversized = run_application(
        &descriptor,
        &[
            "--grant-read".to_owned(),
            format!("note_reader={}", oversized_path.display()),
        ],
    );
    assert_eq!(oversized.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&oversized.stderr).contains("64-byte bound"));
}

#[test]
fn run_app_delivers_an_explicit_wall_clock_grant() {
    let temporary = TemporaryDirectory::new();
    let descriptor = application_descriptor(
        temporary.path(),
        "test.native_application_clock_read",
        "test.native_application_clock_read",
        clock_application(),
        &["ticker"],
    );

    let output = run_application(
        &descriptor,
        &["--grant-time".to_owned(), "ticker".to_owned()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn run_app_rejects_missing_or_malformed_wall_clock_grants() {
    let temporary = TemporaryDirectory::new();
    let descriptor = application_descriptor(
        temporary.path(),
        "test.native_application_clock_read",
        "test.native_application_clock_read",
        clock_application(),
        &["ticker"],
    );

    let missing = run_application(&descriptor, &[]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("missing explicit grants for: ticker")
    );

    let malformed = run_application(
        &descriptor,
        &["--grant-time".to_owned(), "ticker=extra".to_owned()],
    );
    assert_eq!(malformed.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&malformed.stderr).contains("--grant-time requires a capability")
    );
}

#[test]
fn page_reads_require_an_explicit_view_and_refuse_overflow() {
    let tmp = TemporaryDirectory::new();
    let path = tmp.path().join("page");
    let grant = format!("note_reader={}", path.display());
    let page = host_read_application()
        .replace("up_to 64", "up_to 4096")
        .replace("return app.success(bytes);", "if bytes.len == 4096 && bytes[4095] == 255 { return app.success([]); } return app.failure([], 1);");
    let descriptor = application_descriptor(
        tmp.path(),
        "test.native_application_host_read",
        "test.native_application_host_read",
        &page,
        &["note_reader"],
    );
    std::fs::write(&path, [255u8; 4096]).unwrap();
    let args = ["--grant-read-page".to_owned(), grant.clone()];
    let result = run_application(&descriptor, &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        run_application(&descriptor, &["--grant-read".to_owned(), grant])
            .status
            .code(),
        Some(2)
    );
    std::fs::write(&path, [0u8; 4097]).unwrap();
    assert_eq!(run_application(&descriptor, &args).status.code(), Some(2));
    std::fs::write(&path, [0u8; 65]).unwrap();
    let legacy = application_descriptor(
        tmp.path(),
        "test.native_application_host_read",
        "test.native_application_host_read",
        host_read_application(),
        &["note_reader"],
    );
    assert!(!run_application(&legacy, &args).status.success());
}

#[test]
fn digest_grant_refreshes_content_and_refuses_missing_files() {
    use sha2::{Digest, Sha256};
    let tmp = TemporaryDirectory::new();
    let path = tmp.path().join("source");
    let args = [
        "--grant-sha256".to_owned(),
        format!("note_reader={}", path.display()),
    ];
    let descriptor = application_descriptor(
        tmp.path(),
        "test.native_application_host_read",
        "test.native_application_host_read",
        host_read_application(),
        &["note_reader"],
    );
    assert_eq!(run_application(&descriptor, &args).status.code(), Some(2));
    for size in [0, 65_537, 2_097_153] {
        let contents = vec![255u8; size];
        std::fs::write(&path, &contents).unwrap();
        let result = run_application(&descriptor, &args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(result.stdout, Sha256::digest(&contents).to_vec());
    }
}

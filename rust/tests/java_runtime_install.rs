//! Offline end-to-end tests for managed Java runtime installation (Mojang,
//! Azul Zulu, ZIG-006 staging confinement, RPC, CLI, and managed::resolve).

use flate2::{Compression, write::GzEncoder};
use jmcl_core_rust::{
    install::{Error as InstallError, Transport},
    java::{
        detect::Environment,
        installer::{
            self, Event, FetchPolicy, InstallParams, MetadataFetcher, ProviderChoice, Stage,
        },
        managed::{self, Policy, Request, Source},
        receipt::{self, Provider},
        sha256::Sha256,
    },
};
use sha1::{Digest, Sha1};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

fn build_probe_binary(dir: &Path) -> Vec<u8> {
    let binary = dir.join(if cfg!(windows) { "probe.exe" } else { "probe" });
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/java_probe.rs");
    assert!(
        Command::new("rustc")
            .arg(source)
            .arg("-o")
            .arg(&binary)
            .status()
            .unwrap()
            .success()
    );
    std::fs::read(&binary).unwrap()
}

struct FakeFetcher {
    responses: HashMap<String, Vec<u8>>,
    calls: Mutex<Vec<(String, FetchPolicy)>>,
}

impl FakeFetcher {
    fn new(responses: HashMap<String, Vec<u8>>) -> Self {
        Self {
            responses,
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl MetadataFetcher for FakeFetcher {
    fn fetch(
        &self,
        url: &str,
        _max_bytes: usize,
        policy: FetchPolicy,
    ) -> Result<Vec<u8>, &'static str> {
        self.calls.lock().unwrap().push((url.to_owned(), policy));
        self.responses
            .get(url)
            .cloned()
            .ok_or("UnsuccessfulHttpStatus")
    }
}

struct FakeTransport {
    bodies: HashMap<String, Vec<u8>>,
    calls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn new(bodies: HashMap<String, Vec<u8>>) -> Self {
        Self {
            bodies,
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl Transport for FakeTransport {
    fn fetch(&self, url: &str, sink: &mut dyn Write) -> Result<u16, InstallError> {
        self.calls.lock().unwrap().push(url.to_owned());
        let Some(body) = self.bodies.get(url) else {
            return Ok(404);
        };
        for chunk in body.chunks(64 * 1024) {
            sink.write_all(chunk)
                .map_err(|_| InstallError::named("WriteFailed"))?;
        }
        Ok(200)
    }
}

fn append_tar_entry(
    out: &mut Vec<u8>,
    name: &str,
    typeflag: u8,
    mode: u32,
    linkname: &str,
    data: &[u8],
) {
    let mut hdr = [0u8; 512];
    let name_bytes = name.as_bytes();
    let name_copy = name_bytes.len().min(100);
    hdr[..name_copy].copy_from_slice(&name_bytes[..name_copy]);
    let mode_str = format!("{mode:07o}\0");
    hdr[100..108].copy_from_slice(mode_str.as_bytes());
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_val = if typeflag == b'0' {
        data.len() as u64
    } else {
        0
    };
    let size_str = format!("{size_val:011o}\0");
    hdr[124..136].copy_from_slice(size_str.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    let link_bytes = linkname.as_bytes();
    let link_copy = link_bytes.len().min(100);
    hdr[157..157 + link_copy].copy_from_slice(&link_bytes[..link_copy]);
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
    let cksum = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(cksum.as_bytes());
    out.extend_from_slice(&hdr);
    if !data.is_empty() {
        out.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }
}

fn gzip_tar(mut tar: Vec<u8>) -> Vec<u8> {
    tar.resize(tar.len() + 1024, 0);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar).unwrap();
    enc.finish().unwrap()
}

fn sha1_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha1::digest(bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize_hex()
}

fn exe_rel() -> &'static str {
    if cfg!(windows) {
        "bin/java.exe"
    } else {
        "bin/java"
    }
}

fn host_platform() -> &'static str {
    installer::host_platform().unwrap()
}

fn zulu_fixture_responses(
    major: u16,
    platform: &str,
    archive_bytes: &[u8],
) -> (HashMap<String, Vec<u8>>, HashMap<String, Vec<u8>>) {
    let query_url = jmcl_core_rust::java::runtime_plan::zulu_query(major, platform).unwrap();
    let uuid = "pkg-zulu-17";
    let detail_url = format!("https://api.azul.com/metadata/v1/zulu/packages/{uuid}");
    let dl_url = "https://cdn.azul.invalid/zulu17.tar.gz";

    let list_json = serde_json::json!([{
        "package_uuid": uuid,
        "name": "zulu17.50.19-ca-jre17.0.11.tar.gz"
    }]);
    let detail_json = serde_json::json!({
        "package_uuid": uuid,
        "name": "zulu17.50.19-ca-jre17.0.11.tar.gz",
        "download_url": dl_url,
        "sha256_hash": sha256_hex(archive_bytes),
        "size": archive_bytes.len() as u64,
    });

    let mut meta = HashMap::new();
    meta.insert(query_url, serde_json::to_vec(&list_json).unwrap());
    meta.insert(detail_url, serde_json::to_vec(&detail_json).unwrap());

    let mut blobs = HashMap::new();
    blobs.insert(dl_url.to_owned(), archive_bytes.to_vec());
    (meta, blobs)
}

#[test]
fn mojang_install_verifies_persists_skips_reinstall_and_cleans_failures() {
    let tmp = tempfile::tempdir().unwrap();
    let probe_bytes = build_probe_binary(tmp.path());
    let license_bytes = b"GPLv2-with-classpath-exception\n";
    let platform = host_platform();

    let manifest_url = "https://piston-meta.mojang.com/v1/packages/runtime/manifest.json";
    let java_url = "https://piston-data.mojang.com/v1/objects/java-bin";
    let license_url = "https://piston-data.mojang.com/v1/objects/license";

    let mut manifest_files = serde_json::Map::new();
    manifest_files.insert(
        exe_rel().to_owned(),
        serde_json::json!({
            "type": "file",
            "executable": true,
            "downloads": { "raw": { "sha1": sha1_hex(&probe_bytes), "size": probe_bytes.len(), "url": java_url } }
        }),
    );
    manifest_files.insert(
        "legal".to_owned(),
        serde_json::json!({ "type": "directory" }),
    );
    manifest_files.insert(
        "legal/java.base/LICENSE".to_owned(),
        serde_json::json!({
            "type": "file",
            "executable": false,
            "downloads": { "raw": { "sha1": sha1_hex(license_bytes), "size": license_bytes.len(), "url": license_url } }
        }),
    );
    #[cfg(unix)]
    manifest_files.insert(
        "legal/java.compiler/LICENSE".to_owned(),
        serde_json::json!({
            "type": "link",
            "target": "../java.base/LICENSE"
        }),
    );
    let manifest_doc = serde_json::json!({ "files": manifest_files });
    let manifest_bytes = serde_json::to_vec(&manifest_doc).unwrap();
    let catalog_doc = serde_json::json!({
        platform: {
            "java-runtime-gamma": [{
                "manifest": {
                    "sha1": sha1_hex(&manifest_bytes),
                    "size": manifest_bytes.len(),
                    "url": manifest_url
                }
            }]
        }
    });

    let mut meta = HashMap::new();
    meta.insert(
        jmcl_core_rust::java::runtime_plan::CATALOG_URL.to_owned(),
        serde_json::to_vec(&catalog_doc).unwrap(),
    );
    meta.insert(manifest_url.to_owned(), manifest_bytes.clone());

    let mut blobs = HashMap::new();
    blobs.insert(java_url.to_owned(), probe_bytes.clone());
    blobs.insert(license_url.to_owned(), license_bytes.to_vec());

    let fetcher = FakeFetcher::new(meta);
    let transport = FakeTransport::new(blobs);
    let store_dir = tmp.path().join("store");
    let env = Environment::new();

    let events = Mutex::new(Vec::<Event>::new());
    let params = InstallParams {
        component: Some("java-runtime-gamma"),
        major: None,
        provider: ProviderChoice::Mojang,
        platform: Some(platform),
        store_directory: store_dir.to_str().unwrap(),
        workers: 2,
        retries: 1,
    };

    let outcome = installer::install(
        Some(&env),
        &fetcher,
        &transport,
        &params,
        Some(&|ev| events.lock().unwrap().push(ev.clone())),
    )
    .unwrap();
    assert!(!outcome.already_installed);
    assert_eq!(
        outcome.runtime_name,
        format!("mojang-java-runtime-gamma-{platform}")
    );
    assert_eq!(outcome.receipt.provider, Provider::Mojang);
    assert_eq!(outcome.receipt.major_version, 17);
    assert_eq!(outcome.receipt.executable, exe_rel());
    assert_eq!(outcome.receipt.files_total, if cfg!(unix) { 3 } else { 2 });

    let recorded = events.into_inner().unwrap();
    let stages: Vec<Stage> = recorded
        .iter()
        .filter_map(|e| match e {
            Event::Stage(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(
        stages,
        vec![Stage::Resolving, Stage::Downloading, Stage::Verifying]
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, Event::File(f) if f.path == exe_rel()))
    );

    let installed_dir = store_dir.join("runtimes").join(&outcome.runtime_name);
    assert_eq!(
        std::fs::read(installed_dir.join("legal/java.base/LICENSE")).unwrap(),
        license_bytes
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(installed_dir.join(exe_rel()))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);
        assert!(
            std::fs::symlink_metadata(installed_dir.join("legal/java.compiler/LICENSE"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    // Second install hits existing receipt without network activity.
    let fetcher_calls_before = fetcher.calls.lock().unwrap().len();
    let transport_calls_before = transport.calls.lock().unwrap().len();
    let second = installer::install(Some(&env), &fetcher, &transport, &params, None).unwrap();
    assert!(second.already_installed);
    assert_eq!(fetcher.calls.lock().unwrap().len(), fetcher_calls_before);
    assert_eq!(
        transport.calls.lock().unwrap().len(),
        transport_calls_before
    );

    // Major mismatch cleans up staging and does not publish runtime.
    let bad_params = InstallParams {
        component: Some("java-runtime-delta"), // expects major 21, probe returns 17
        major: None,
        provider: ProviderChoice::Mojang,
        platform: Some(platform),
        store_directory: store_dir.to_str().unwrap(),
        workers: 1,
        retries: 0,
    };
    let mut bad_catalog = catalog_doc;
    bad_catalog[platform]["java-runtime-delta"] = serde_json::json!([{
        "manifest": {
            "sha1": sha1_hex(&manifest_bytes),
            "size": manifest_bytes.len(),
            "url": manifest_url
        }
    }]);
    let mut bad_meta = HashMap::new();
    bad_meta.insert(
        jmcl_core_rust::java::runtime_plan::CATALOG_URL.to_owned(),
        serde_json::to_vec(&bad_catalog).unwrap(),
    );
    bad_meta.insert(manifest_url.to_owned(), manifest_bytes);
    let bad_fetcher = FakeFetcher::new(bad_meta);
    let err =
        installer::install(Some(&env), &bad_fetcher, &transport, &bad_params, None).unwrap_err();
    assert_eq!(err, "ManagedRuntimeMajorMismatch");
    for entry in std::fs::read_dir(store_dir.join("runtimes")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(!name.contains(".staging-"), "leftover staging: {name}");
        assert!(!name.contains("delta"));
    }
}

#[test]
fn zulu_auto_fallback_install_extracts_and_resolves_via_managed() {
    let tmp = tempfile::tempdir().unwrap();
    let probe_bytes = build_probe_binary(tmp.path());
    let platform = host_platform();

    let mut tar = Vec::new();
    append_tar_entry(&mut tar, "zulu17.50/", b'5', 0o755, "", b"");
    append_tar_entry(&mut tar, "zulu17.50/bin/", b'5', 0o755, "", b"");
    append_tar_entry(
        &mut tar,
        &format!("zulu17.50/{}", exe_rel()),
        b'0',
        0o755,
        "",
        &probe_bytes,
    );
    append_tar_entry(
        &mut tar,
        "zulu17.50/legal/java.base/LICENSE",
        b'0',
        0o644,
        "",
        b"ZULU\n",
    );
    #[cfg(unix)]
    append_tar_entry(
        &mut tar,
        "zulu17.50/legal/java.compiler/LICENSE",
        b'2',
        0o777,
        "../java.base/LICENSE",
        b"",
    );
    let archive_bytes = gzip_tar(tar);

    let (mut meta, blobs) = zulu_fixture_responses(17, platform, &archive_bytes);
    // Empty Mojang catalog forces Auto to fall back to Zulu.
    meta.insert(
        jmcl_core_rust::java::runtime_plan::CATALOG_URL.to_owned(),
        br#"{}"#.to_vec(),
    );

    let fetcher = FakeFetcher::new(meta);
    let transport = FakeTransport::new(blobs);
    let store_dir = tmp.path().join("store");
    let env = Environment::new();

    // ProviderChoice::Mojang rejects when Mojang has no component.
    let mojang_only = InstallParams {
        component: None,
        major: Some(17),
        provider: ProviderChoice::Mojang,
        platform: Some(platform),
        store_directory: store_dir.to_str().unwrap(),
        workers: 1,
        retries: 0,
    };
    assert_eq!(
        installer::install(Some(&env), &fetcher, &transport, &mojang_only, None).unwrap_err(),
        "RuntimeComponentUnavailable"
    );

    // Wire managed::resolve downloader directly into installer::install (Auto -> falls back to Zulu).
    // detect::discover scans system JVM directories (e.g. /usr/lib/jvm on Linux) even with an empty
    // Environment, so an unmatched arch ensures managed::resolve exercises the download callback
    // deterministically on hosts that have a system JDK 17 installed.
    let request = Request {
        required_major: 17,
        component: None,
        arch: "nonexistent-test-arch".into(),
        policy: Policy::Managed,
        java_paths: vec![],
        java_override: None,
        store_directory: store_dir.to_str().unwrap().into(),
        allow_download: true,
    };
    let events = Mutex::new(Vec::<Event>::new());
    let resolved = managed::resolve(Some(&env), &request, &mut |major, store| {
        let p = InstallParams {
            component: None,
            major: Some(major),
            provider: ProviderChoice::Auto,
            platform: None,
            store_directory: store,
            workers: 4,
            retries: 1,
        };
        let outcome = installer::install(
            Some(&env),
            &fetcher,
            &transport,
            &p,
            Some(&|ev| events.lock().unwrap().push(ev.clone())),
        )?;
        Ok(PathBuf::from(store)
            .join("runtimes")
            .join(&outcome.runtime_name)
            .join(&outcome.receipt.executable)
            .to_str()
            .unwrap()
            .to_owned())
    })
    .unwrap();

    assert_eq!(resolved.source, Source::Managed);
    assert_eq!(resolved.runtime.major_version, 17);
    let runtime_dir = store_dir
        .join("runtimes")
        .join(format!("zulu-17-{platform}"));
    assert!(!runtime_dir.join("archive.tar.gz").exists());
    assert!(runtime_dir.join(receipt::NAME).exists());

    let stages: Vec<Stage> = events
        .into_inner()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::Stage(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(
        stages,
        vec![
            Stage::Resolving,
            Stage::Resolving,
            Stage::Resolving,
            Stage::Downloading,
            Stage::Extracting,
            Stage::Verifying
        ]
    );

    let recheck_request = Request {
        required_major: 17,
        component: None,
        arch: managed::host_arch().unwrap().into(),
        policy: Policy::Managed,
        java_paths: vec![],
        java_override: None,
        store_directory: store_dir.to_str().unwrap().into(),
        allow_download: false,
    };
    let rechecked = managed::resolve(Some(&env), &recheck_request, &mut |_, _| {
        panic!("installed managed runtime should resolve without downloading")
    })
    .unwrap();
    assert_eq!(rechecked.source, Source::Managed);
    assert_eq!(rechecked.runtime.major_version, 17);
}

#[cfg(unix)]
#[test]
fn zig006_malicious_zulu_archive_fails_and_cleans_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let platform = host_platform();

    let mut tar = Vec::new();
    append_tar_entry(&mut tar, "top/sub/", b'5', 0o755, "", b"");
    append_tar_entry(&mut tar, "top/sub/link", b'2', 0o777, "..", b"");
    append_tar_entry(&mut tar, "top/sub/link/escaped", b'0', 0o644, "", b"evil");
    let bad_archive = gzip_tar(tar);

    let (meta, blobs) = zulu_fixture_responses(17, platform, &bad_archive);
    let fetcher = FakeFetcher::new(meta);
    let transport = FakeTransport::new(blobs);
    let store_dir = tmp.path().join("store");
    let env = Environment::new();

    let params = InstallParams {
        component: None,
        major: Some(17),
        provider: ProviderChoice::Zulu,
        platform: Some(platform),
        store_directory: store_dir.to_str().unwrap(),
        workers: 1,
        retries: 0,
    };
    let err = installer::install(Some(&env), &fetcher, &transport, &params, None).unwrap_err();
    assert_eq!(err, "UnsafeArchivePath");
    assert!(!tmp.path().join("escaped").exists());
    for entry in std::fs::read_dir(store_dir.join("runtimes")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(!name.contains(".staging-"), "leftover staging: {name}");
        assert!(!name.starts_with("zulu-17"));
    }
}

#[test]
fn rpc_and_cli_validate_params_and_report_existing_runtime() {
    let tmp = tempfile::tempdir().unwrap();
    let probe_bytes = build_probe_binary(tmp.path());
    let platform = host_platform();
    let store_dir = tmp.path().join("store");
    let runtime_name = format!("mojang-java-runtime-gamma-{platform}");
    let runtime_dir = store_dir.join("runtimes").join(&runtime_name);
    std::fs::create_dir_all(runtime_dir.join("bin")).unwrap();
    let exe_path = runtime_dir.join(exe_rel());
    std::fs::write(&exe_path, &probe_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let r = receipt::parse(
        &serde_json::to_vec(&serde_json::json!({
            "provider": "mojang",
            "id": "java-runtime-gamma",
            "platform": platform,
            "major_version": 17,
            "java_home": "",
            "executable": exe_rel(),
            "component": "java-runtime-gamma",
            "source_url": "https://piston-meta.mojang.com/v1/packages/abc/manifest.json",
            "files_total": 1,
            "bytes_total": probe_bytes.len() as u64,
            "installed_at_ms": 1234
        }))
        .unwrap(),
    )
    .unwrap();
    jmcl_core_rust::java::store::write_receipt(&runtime_dir, &r).unwrap();

    let bin = env!("CARGO_BIN_EXE_jmcl-core-rust");

    // 1. RPC protocol validation + already_installed success.
    let mut child = Command::new(bin)
        .arg("rpc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let reqs = [
            serde_json::json!({"protocol":1,"id":"r1","method":"java.runtime.install"}),
            serde_json::json!({"protocol":1,"id":"r2","method":"java.runtime.install","params":{"major":17,"provider":"bogus"}}),
            serde_json::json!({"protocol":1,"id":"r3","method":"java.runtime.install","params":{"component":"a","major":17}}),
            serde_json::json!({"protocol":1,"id":"r4","method":"java.runtime.install","params":{"major":17,"workers":0}}),
            serde_json::json!({
                "protocol": 1,
                "id": "r5",
                "method": "java.runtime.install",
                "params": {
                    "component": "java-runtime-gamma",
                    "platform": platform,
                    "store_directory": store_dir.to_str().unwrap()
                }
            }),
        ];
        for req in reqs {
            writeln!(stdin, "{req}").unwrap();
        }
    }
    let reader = BufReader::new(child.stdout.take().unwrap());
    let lines: Vec<serde_json::Value> = reader
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    assert!(child.wait().unwrap().success());
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["error"]["code"], "INVALID_PARAMS");
    assert_eq!(lines[1]["error"]["code"], "INVALID_PARAMS");
    assert_eq!(lines[2]["error"]["code"], "INVALID_PARAMS");
    assert_eq!(lines[3]["error"]["code"], "INVALID_PARAMS");
    assert_eq!(lines[4]["event"], "result");
    assert_eq!(lines[4]["result"]["already_installed"], true);
    assert_eq!(lines[4]["result"]["runtime"]["name"], runtime_name);
    assert_eq!(lines[4]["result"]["runtime"]["provider"], "mojang");
    assert_eq!(lines[4]["result"]["runtime"]["major_version"], 17);

    // 2. CLI validation exit code 2 and --json + text output.
    let bad = Command::new(bin)
        .args(["java", "runtime", "install"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let json_out = Command::new(bin)
        .args([
            "java",
            "runtime",
            "install",
            "--component",
            "java-runtime-gamma",
            "--platform",
            platform,
            "--store",
            store_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["protocol"], 1);
    assert_eq!(parsed["result"]["already_installed"], true);
    assert_eq!(parsed["result"]["runtime"]["name"], runtime_name);

    let text_out = Command::new(bin)
        .args([
            "java",
            "runtime",
            "install",
            "--component",
            "java-runtime-gamma",
            "--platform",
            platform,
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(text_out.status.success());
    let text = String::from_utf8(text_out.stdout).unwrap();
    assert!(text.contains(&format!("runtime\t{runtime_name}\n")));
    assert!(text.contains("alreadyInstalled\ttrue\n"));
    assert!(text.contains("provider\tmojang\n"));
    assert!(text.contains("major\t17\n"));
}

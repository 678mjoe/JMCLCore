//! Java discovery and existing managed-runtime receipt compatibility.
//! Network installation/selection is wired separately once metadata transport lands.
pub mod detect;
pub mod installer;
pub mod receipt;
pub mod rpc;
pub mod sha256;
pub(crate) mod staging;
pub mod store;
pub mod tar_extract;
use crate::protocol::RpcError;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::io::{self, Write};
#[derive(Default, Deserialize)]
struct DetectParams {
    #[serde(default)]
    paths: Vec<String>,
}
fn default_store() -> String {
    ".jmclcore".into()
}
#[derive(Deserialize)]
struct ListParams {
    #[serde(default = "default_store")]
    store_directory: String,
}
#[derive(Deserialize)]
struct RemoveParams {
    runtime: String,
    #[serde(default = "default_store")]
    store_directory: String,
}
fn invalid(message: &str) -> RpcError {
    RpcError::new("INVALID_PARAMS", message)
}
fn runtime_error(e: &str) -> RpcError {
    match e {
        "InvalidInput"
        | "InvalidWorkerCount"
        | "InvalidRetryCount"
        | "InvalidRuntimeId"
        | "InvalidRuntimeName"
        | "InvalidRuntimePlatform" => invalid("Managed runtime parameters are invalid"),
        "RuntimeNotFound" => RpcError::new(
            "JAVA_RUNTIME_NOT_FOUND",
            "The managed runtime was not found",
        ),
        _ => RpcError::new("JAVA_RUNTIME_ERROR", "Managed runtime operation failed"),
    }
}
pub fn handle(method: &str, params: Option<&RawValue>) -> Option<Result<Value, RpcError>> {
    match method {
        "java.detect" => Some((|| {
            let p = match params {
                Some(p) => object_params::<DetectParams>(p)
                    .map_err(|_| invalid("java.detect paths must be strings"))?,
                None => DetectParams::default(),
            };
            let env = std::env::vars_os().collect();
            let d = detect::detect(&env, &p.paths).map_err(|e| {
                if e == "JavaNotFound" {
                    RpcError::new("JAVA_NOT_FOUND", "No Java executable candidates were found")
                } else {
                    RpcError::new(
                        "JAVA_DETECTION_FAILED",
                        "Failed to discover local Java runtimes",
                    )
                }
            })?;
            Ok(serde_json::to_value(d).expect("public Java metadata serializes"))
        })()),
        "java.runtime.list" => Some((|| {
            let p = match params {
                Some(p) => object_params::<ListParams>(p)
                    .map_err(|_| invalid("java.runtime.list parameters are invalid"))?,
                None => ListParams {
                    store_directory: default_store(),
                },
            };
            if p.store_directory.is_empty() {
                return Err(invalid("store directory must not be empty"));
            };
            let docs = store::list_read(&p.store_directory).map_err(runtime_error)?;
            Ok(
                serde_json::json!({"runtimes":docs.iter().map(|d|d.receipt.rpc(&d.name)).collect::<Vec<_>>()}),
            )
        })()),
        "java.runtime.remove" => Some((|| {
            let raw =
                params.ok_or_else(|| invalid("java.runtime.remove requires a runtime name"))?;
            let p: RemoveParams = object_params(raw)
                .map_err(|_| invalid("java.runtime.remove parameters are invalid"))?;
            if p.runtime.is_empty() || p.store_directory.is_empty() {
                return Err(invalid(
                    "runtime name and store directory must not be empty",
                ));
            };
            store::remove(&p.store_directory, &p.runtime).map_err(runtime_error)?;
            Ok(serde_json::json!({"removed":true,"runtime":p.runtime}))
        })()),
        _ => None,
    }
}
fn parse_store(args: &[String], allow_json: bool) -> Result<(String, bool), ()> {
    let mut store = default_store();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--json" && allow_json {
            json = true;
            i += 1;
            continue;
        }
        if args[i] != "--store" || i + 1 >= args.len() || args[i + 1].is_empty() {
            return Err(());
        }
        store = args[i + 1].clone();
        i += 2;
    }
    Ok((store, json))
}
pub fn cli(args: &[String], out: &mut impl Write, err: &mut impl Write) -> io::Result<u8> {
    match args.first().map(String::as_str) {
        Some("detect") => {
            let mut paths = vec![];
            let mut json = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--json" => {
                        json = true;
                        i += 1
                    }
                    "--path" if i + 1 < args.len() && !args[i + 1].is_empty() => {
                        paths.push(args[i + 1].clone());
                        i += 2
                    }
                    _ => {
                        writeln!(err, "usage: jmcl-core java detect [--path PATH] [--json]")?;
                        return Ok(2);
                    }
                }
            }
            let env = std::env::vars_os().collect();
            let d = match detect::detect(&env, &paths) {
                Ok(d) => d,
                Err(e) => {
                    writeln!(err, "Java detection failed: {e}")?;
                    return Ok(1);
                }
            };
            if json {
                serde_json::to_writer(&mut *out, &serde_json::json!({"protocol":1,"result":d}))?;
                writeln!(out)?;
                return Ok(0);
            }
            for r in &d.runtimes {
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}",
                    r.executable,
                    r.major_version,
                    r.os_arch,
                    r.vendor.as_deref().unwrap_or("unknown")
                )?
            }
            for f in d.failures {
                writeln!(
                    err,
                    "Java probe failed: {} ({})",
                    f.executable, f.error_name
                )?
            }
            Ok(if d.runtimes.is_empty() { 1 } else { 0 })
        }
        Some("runtime") => match args.get(1).map(String::as_str) {
            Some("list") => {
                let (store, json) = match parse_store(&args[2..], true) {
                    Ok(p) => p,
                    Err(()) => {
                        writeln!(
                            err,
                            "usage: jmcl-core java runtime list [--store DIR] [--json]"
                        )?;
                        return Ok(2);
                    }
                };
                let docs = match store::list_read(&store) {
                    Ok(d) => d,
                    Err(e) => {
                        writeln!(err, "failed to list managed runtimes: {e}")?;
                        return Ok(1);
                    }
                };
                if json {
                    let v = serde_json::json!({"protocol":1,"result":{"runtimes":docs.iter().map(|d|d.receipt.cli(&d.name)).collect::<Vec<_>>()}});
                    serde_json::to_writer(&mut *out, &v)?;
                    writeln!(out)?;
                } else {
                    for d in docs {
                        write!(
                            out,
                            "{}\t{}\t{}\t",
                            d.name,
                            match d.receipt.provider {
                                receipt::Provider::Mojang => "mojang",
                                receipt::Provider::Zulu => "zulu",
                            },
                            d.receipt.major_version
                        )?;
                        out.write_all(
                            d.receipt
                                .version
                                .as_ref()
                                .map(|v| v.0.as_slice())
                                .unwrap_or(b"unknown"),
                        )?;
                        out.write_all(b"\t")?;
                        out.write_all(&d.receipt.executable.0)?;
                        out.write_all(b"\n")?;
                    }
                }
                Ok(0)
            }
            Some("remove") => {
                let parsed = args
                    .get(2)
                    .filter(|v| !v.is_empty())
                    .and_then(|name| parse_store(&args[3..], false).ok().map(|p| (name, p)));
                let Some((name, (store, _))) = parsed else {
                    writeln!(
                        err,
                        "usage: jmcl-core java runtime remove NAME [--store DIR]"
                    )?;
                    return Ok(2);
                };
                if let Err(e) = store::remove(&store, name) {
                    writeln!(err, "managed runtime remove failed: {e}")?;
                    return Ok(1);
                }
                writeln!(out, "removed\t{name}")?;
                Ok(0)
            }
            Some("install") => run_runtime_install(&args[2..], out, err),
            _ => {
                writeln!(
                    err,
                    "usage: jmcl-core java runtime <list|install|remove> [options]"
                )?;
                Ok(2)
            }
        },
        Some("select") => select::cli(&args[1..], out, err),
        _ => {
            writeln!(
                err,
                "usage: jmcl-core java <detect|select|runtime> [options]"
            )?;
            Ok(2)
        }
    }
}

fn object_params<T: serde::de::DeserializeOwned>(raw: &RawValue) -> Result<T, serde_json::Error> {
    if !raw.get().trim_start().starts_with('{') {
        return serde_json::from_str("!");
    }
    serde_json::from_str(raw.get())
}

pub(crate) fn write_cli_runtime_event(
    err: &mut impl Write,
    event: &installer::Event,
    last_percent: &mut u64,
) -> io::Result<()> {
    match event {
        installer::Event::Stage(stage) => writeln!(err, "stage: {}", stage.as_str())?,
        installer::Event::Retry(retry) => writeln!(
            err,
            "retry {}/{}: {} ({})",
            retry.attempt, retry.max_attempts, retry.path, retry.error_name
        )?,
        installer::Event::Progress(progress) => {
            if progress.bytes_total == 0 {
                return Ok(());
            }
            let percent = progress.bytes_processed * 100 / progress.bytes_total;
            let completed = progress.files_completed == progress.files_total;
            if !completed && percent < *last_percent + 10 {
                return Ok(());
            }
            *last_percent = percent;
            writeln!(
                err,
                "download progress: {}/{} files, {}/{} bytes",
                progress.files_completed,
                progress.files_total,
                progress.bytes_processed,
                progress.bytes_total
            )?;
        }
        installer::Event::File(_) => {}
    }
    err.flush()
}

fn run_runtime_install(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    const USAGE: &str = "usage: jmcl-core java runtime install (--component NAME | --major N) [--provider auto|mojang|zulu] [--platform PLATFORM] [--store DIR] [--workers N] [--retries N] [--json]";
    let mut store = default_store();
    let mut component: Option<String> = None;
    let mut major: Option<u16> = None;
    let mut provider = installer::ProviderChoice::Auto;
    let mut platform: Option<String> = None;
    let mut workers: u8 = 8;
    let mut retries: u8 = 2;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--json" {
            json = true;
            i += 1;
            continue;
        }
        if i + 1 >= args.len() {
            writeln!(err, "{USAGE}")?;
            return Ok(2);
        }
        let val = &args[i + 1];
        match arg {
            "--component" => {
                if val.is_empty() {
                    writeln!(err, "{USAGE}")?;
                    return Ok(2);
                }
                component = Some(val.clone());
            }
            "--major" => {
                let Ok(m) = val.parse::<u16>() else {
                    writeln!(err, "invalid --major value")?;
                    return Ok(2);
                };
                if m == 0 {
                    writeln!(err, "invalid --major value")?;
                    return Ok(2);
                }
                major = Some(m);
            }
            "--provider" => {
                let Some(p) = installer::ProviderChoice::parse(val) else {
                    writeln!(err, "provider must be auto, mojang, or zulu")?;
                    return Ok(2);
                };
                provider = p;
            }
            "--platform" => {
                if receipt::platform_target(val).is_none() {
                    writeln!(err, "unknown platform")?;
                    return Ok(2);
                }
                platform = Some(val.clone());
            }
            "--store" => {
                if val.is_empty() {
                    writeln!(err, "{USAGE}")?;
                    return Ok(2);
                }
                store = val.clone();
            }
            "--workers" => {
                let Ok(w) = val.parse::<u8>() else {
                    writeln!(err, "{USAGE}")?;
                    return Ok(2);
                };
                workers = w;
            }
            "--retries" => {
                let Ok(r) = val.parse::<u8>() else {
                    writeln!(err, "{USAGE}")?;
                    return Ok(2);
                };
                retries = r;
            }
            _ => {
                writeln!(err, "{USAGE}")?;
                return Ok(2);
            }
        }
        i += 2;
    }

    if component.is_some() == major.is_some() {
        writeln!(err, "exactly one of --component or --major is required")?;
        return Ok(2);
    }

    let env = std::env::vars_os().collect();
    let mut last_percent = 0u64;
    let outcome_res = crate::install::stream::stream(
        |sink| {
            let params = installer::InstallParams {
                component: component.as_deref(),
                major,
                provider,
                platform: platform.as_deref(),
                store_directory: &store,
                workers,
                retries,
            };
            installer::install_production(
                Some(&env),
                &params,
                Some(&|ev: &installer::Event| {
                    let _ = sink(ev.clone());
                }),
            )
        },
        |ev| write_cli_runtime_event(err, &ev, &mut last_percent),
    )?;

    let outcome = match outcome_res {
        Ok(o) => o,
        Err(e) => {
            writeln!(err, "managed runtime install failed: {e}")?;
            return Ok(1);
        }
    };

    if json {
        let v = serde_json::json!({
            "protocol": crate::PROTOCOL,
            "result": {
                "already_installed": outcome.already_installed,
                "runtime": outcome.receipt.cli(&outcome.runtime_name),
            }
        });
        serde_json::to_writer(&mut *out, &v)?;
        writeln!(out)?;
        return Ok(0);
    }

    let r = &outcome.receipt;
    writeln!(out, "runtime\t{}", outcome.runtime_name)?;
    writeln!(
        out,
        "alreadyInstalled\t{}",
        if outcome.already_installed {
            "true"
        } else {
            "false"
        }
    )?;
    writeln!(
        out,
        "provider\t{}",
        match r.provider {
            receipt::Provider::Mojang => "mojang",
            receipt::Provider::Zulu => "zulu",
        }
    )?;
    writeln!(out, "major\t{}", r.major_version)?;
    writeln!(
        out,
        "version\t{}",
        r.version.as_deref().unwrap_or("unknown")
    )?;
    writeln!(out, "vendor\t{}", r.vendor.as_deref().unwrap_or("unknown"))?;
    writeln!(out, "executable\t{}", r.executable)?;
    Ok(0)
}

pub mod managed;

pub mod select;

pub mod runtime_plan;

#[cfg(unix)]
mod direct_exec;

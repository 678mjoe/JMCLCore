use super::installer::{self, Event, InstallParams, ProviderChoice};
use crate::{
    PROTOCOL,
    install::stream,
    json_number,
    protocol::{self, RpcError},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::io::{self, Write};

fn default_provider() -> String {
    "auto".into()
}
fn default_store() -> String {
    ".jmclcore".into()
}
fn default_workers() -> u8 {
    8
}
fn default_retries() -> u8 {
    2
}

fn de_opt_u16<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    let raw = Option::<&RawValue>::deserialize(d)?;
    match raw {
        None => Ok(None),
        Some(v) if v.get() == "null" => Ok(None),
        Some(v) => json_number::typed_raw(v.get(), 16)
            .map(|n| Some(n as u16))
            .map_err(|e| serde::de::Error::custom(e.name())),
    }
}

fn de_u8<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    let raw = <&RawValue>::deserialize(d)?;
    json_number::typed_raw(raw.get(), 8)
        .map(|n| n as u8)
        .map_err(|e| serde::de::Error::custom(e.name()))
}

#[derive(Deserialize)]
struct InstallRpcParams {
    #[serde(default)]
    component: Option<String>,
    #[serde(default, deserialize_with = "de_opt_u16")]
    major: Option<u16>,
    #[serde(default = "default_provider")]
    provider: String,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default = "default_store")]
    store_directory: String,
    #[serde(default = "default_workers", deserialize_with = "de_u8")]
    workers: u8,
    #[serde(default = "default_retries", deserialize_with = "de_u8")]
    retries: u8,
}

#[derive(Serialize)]
struct StageEnvelope<'a> {
    protocol: u32,
    id: &'a str,
    event: &'static str,
    stage: &'static str,
}

#[derive(Serialize)]
struct FileEnvelope<'a> {
    protocol: u32,
    id: &'a str,
    event: &'static str,
    file: &'a installer::FileEvent,
}

#[derive(Serialize)]
struct RetryEnvelope<'a> {
    protocol: u32,
    id: &'a str,
    event: &'static str,
    retry: &'a installer::RetryEvent,
}

#[derive(Serialize)]
struct ProgressEnvelope<'a> {
    protocol: u32,
    id: &'a str,
    event: &'static str,
    progress: &'a installer::Progress,
}

#[derive(Serialize)]
struct ResultEnvelope<'a> {
    protocol: u32,
    id: &'a str,
    event: &'static str,
    result: InstallResultBody,
}

#[derive(Serialize)]
struct InstallResultBody {
    already_installed: bool,
    runtime: serde_json::Value,
}

pub fn write_event(out: &mut impl Write, id: &str, event: &Event) -> io::Result<()> {
    match event {
        Event::Stage(stage) => serde_json::to_writer(
            &mut *out,
            &StageEnvelope {
                protocol: PROTOCOL,
                id,
                event: "stage",
                stage: stage.as_str(),
            },
        )?,
        Event::File(file) => serde_json::to_writer(
            &mut *out,
            &FileEnvelope {
                protocol: PROTOCOL,
                id,
                event: "file",
                file,
            },
        )?,
        Event::Retry(retry) => serde_json::to_writer(
            &mut *out,
            &RetryEnvelope {
                protocol: PROTOCOL,
                id,
                event: "retry",
                retry,
            },
        )?,
        Event::Progress(progress) => serde_json::to_writer(
            &mut *out,
            &ProgressEnvelope {
                protocol: PROTOCOL,
                id,
                event: "progress",
                progress,
            },
        )?,
    }
    out.write_all(b"\n")?;
    out.flush()
}

pub fn runtime_error(err: &str) -> RpcError {
    match err {
        "InvalidInput"
        | "InvalidWorkerCount"
        | "InvalidRetryCount"
        | "InvalidRuntimeId"
        | "InvalidRuntimeName"
        | "InvalidRuntimePlatform"
        | "InvalidJavaRequirement" => {
            RpcError::new("INVALID_PARAMS", "Managed runtime parameters are invalid")
        }
        "UnsupportedPlatform" => {
            RpcError::new("UNSUPPORTED_PLATFORM", "The host platform is not supported")
        }
        "EnvironmentUnavailable" => RpcError::new(
            "ENVIRONMENT_UNAVAILABLE",
            "Process environment is unavailable",
        ),
        "RuntimeComponentUnavailable" | "RuntimePackageUnavailable" => RpcError::new(
            "JAVA_RUNTIME_UNAVAILABLE",
            "No managed runtime covers the requested version and platform",
        ),
        "ManagedRuntimeProbeFailed" | "ManagedRuntimeMajorMismatch" | "JavaHomeNotFound" => {
            RpcError::new(
                "JAVA_RUNTIME_INVALID",
                "The installed managed runtime failed verification",
            )
        }
        "RuntimeNotFound" => RpcError::new(
            "JAVA_RUNTIME_NOT_FOUND",
            "The managed runtime was not found",
        ),
        "MetadataFetchTimeout" => RpcError::new(
            "METADATA_TIMEOUT",
            "Managed runtime metadata fetch timed out",
        ),
        "DownloadHashMismatch"
        | "DownloadSizeMismatch"
        | "RuntimeManifestMismatch"
        | "UnsuccessfulHttpStatus"
        | "ResponseTooLarge"
        | "DownloadFailed" => RpcError::new(
            "DOWNLOAD_FAILED",
            "A managed runtime download could not be verified",
        ),
        "InvalidRuntimeManifest"
        | "RuntimeManifestConflict"
        | "InvalidLinkTarget"
        | "UnsafeArchivePath"
        | "InvalidArchive" => {
            RpcError::new("INVALID_METADATA", "Managed runtime metadata is invalid")
        }
        _ => RpcError::new("JAVA_RUNTIME_ERROR", "Managed runtime operation failed"),
    }
}

pub fn handle(
    out: &mut impl Write,
    id: &str,
    method: &str,
    raw: Option<&RawValue>,
) -> Option<io::Result<()>> {
    if method != "java.runtime.install" {
        return None;
    }
    let Some(raw) = raw else {
        return Some(protocol::error(
            out,
            Some(id),
            "INVALID_PARAMS",
            "java.runtime.install requires a component or major version",
        ));
    };
    let params: InstallRpcParams = match super::object_params(raw) {
        Ok(p) => p,
        Err(_) => {
            return Some(protocol::error(
                out,
                Some(id),
                "INVALID_PARAMS",
                "java.runtime.install parameters are invalid",
            ));
        }
    };
    let Some(provider) = ProviderChoice::parse(&params.provider) else {
        return Some(protocol::error(
            out,
            Some(id),
            "INVALID_PARAMS",
            "provider must be auto, mojang, or zulu",
        ));
    };
    if (params.component.is_none() == params.major.is_none())
        || params.component.as_deref().is_some_and(str::is_empty)
        || params.major == Some(0)
        || params.store_directory.is_empty()
        || params.workers == 0
        || params.workers > 32
        || params.retries > 5
    {
        return Some(protocol::error(
            out,
            Some(id),
            "INVALID_PARAMS",
            "java.runtime.install requires exactly one of component or major, a store directory, and in-range workers/retries",
        ));
    }

    let env = std::env::vars_os().collect();
    let result = stream::stream(
        |sink| {
            let install_params = InstallParams {
                component: params.component.as_deref(),
                major: params.major,
                provider,
                platform: params.platform.as_deref(),
                store_directory: &params.store_directory,
                workers: params.workers,
                retries: params.retries,
            };
            installer::install_production(
                Some(&env),
                &install_params,
                Some(&|ev: &Event| {
                    let _ = sink(ev.clone());
                }),
            )
        },
        |event| write_event(out, id, &event),
    );

    let outcome = match result {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => {
            let e = runtime_error(err);
            return Some(protocol::error(out, Some(id), &e.code, &e.message));
        }
        Err(io_err) => return Some(Err(io_err)),
    };

    let body = InstallResultBody {
        already_installed: outcome.already_installed,
        runtime: outcome.receipt.rpc(&outcome.runtime_name),
    };
    let res = (|| {
        serde_json::to_writer(
            &mut *out,
            &ResultEnvelope {
                protocol: PROTOCOL,
                id,
                event: "result",
                result: body,
            },
        )?;
        out.write_all(b"\n")?;
        out.flush()
    })();
    Some(res)
}

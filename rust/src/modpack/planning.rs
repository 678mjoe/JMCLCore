use super::{
    Error, Selection,
    schema::{self, Curseforge, Mrpack},
};
use crate::content::modrinth::MetadataBytes;
use crate::{
    content::registry::{EntryRecord, Kind, Provider, Source},
    plan::{Target, Usage},
};
pub const MAX_PACK_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_PACK_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_OVERRIDE_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_OVERRIDES_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_OVERRIDE_COUNT: usize = 65_536;
#[derive(Debug)]
pub enum Pack {
    Modrinth(Mrpack),
    Curseforge(Curseforge),
}
impl Pack {
    pub fn inspect(bytes: &[u8], has_api_key: bool) -> Result<Self, Error> {
        if bytes.len() > MAX_PACK_BYTES {
            return Err("ModpackTooLarge".into());
        }
        if let Some(entry) = super::archive::find(bytes, "modrinth.index.json")? {
            return Ok(Self::Modrinth(Mrpack::parse(&super::archive::read(
                bytes,
                &entry,
                Mrpack::MAX_BYTES,
            )?)?));
        }
        if let Some(entry) = super::archive::find(bytes, "manifest.json")? {
            if !has_api_key {
                return Err("CurseforgeApiKeyRequired".into());
            }
            return Ok(Self::Curseforge(Curseforge::parse(&super::archive::read(
                bytes,
                &entry,
                Curseforge::MAX_BYTES,
            )?)?));
        }
        Err("UnknownModpackFormat".into())
    }
    pub fn inspect_archive<R: std::io::Read + std::io::Seek>(
        archive: &mut super::archive::FileArchive<R>,
        has_api_key: bool,
    ) -> Result<Self, Error> {
        if let Some(entry) = archive.find("modrinth.index.json")? {
            return Ok(Self::Modrinth(Mrpack::parse(
                &archive.read_entry(&entry, Mrpack::MAX_BYTES)?,
            )?));
        }
        if let Some(entry) = archive.find("manifest.json")? {
            if !has_api_key {
                return Err("CurseforgeApiKeyRequired".into());
            }
            return Ok(Self::Curseforge(Curseforge::parse(
                &archive.read_entry(&entry, Curseforge::MAX_BYTES)?,
            )?));
        }
        Err("UnknownModpackFormat".into())
    }
    pub fn identity(&self) -> Result<(MetadataBytes, String, Option<Selection>), Error> {
        match self {
            Self::Modrinth(p) => Ok((
                display_name(&p.name, p.version.as_ref()),
                String::from_utf8(p.dependencies.minecraft.as_bytes().to_vec())
                    .map_err(|_| Error::from("InvalidGameVersion"))?,
                p.dependencies.loader()?,
            )),
            Self::Curseforge(p) => Ok((
                display_name(&p.name, p.version.as_ref()),
                String::from_utf8(p.minecraft.version.as_bytes().to_vec())
                    .map_err(|_| Error::from("InvalidGameVersion"))?,
                p.minecraft.loader()?,
            )),
        }
    }
    pub fn override_directories(&self) -> Vec<&[u8]> {
        match self {
            Self::Modrinth(_) => vec![b"overrides", b"client-overrides"],
            Self::Curseforge(p) => vec![
                p.overrides
                    .as_ref()
                    .map(MetadataBytes::as_bytes)
                    .unwrap_or(b"overrides"),
            ],
        }
    }
}
fn display_name(name: &MetadataBytes, version: Option<&MetadataBytes>) -> MetadataBytes {
    let mut bytes = name.as_bytes().to_vec();
    if let Some(version) = version {
        bytes.push(b' ');
        bytes.extend_from_slice(version.as_bytes());
    }
    bytes.into()
}
fn kind(path: &[u8]) -> Option<Kind> {
    [Kind::Mod, Kind::Resourcepack, Kind::Shaderpack]
        .into_iter()
        .find(|k| {
            path.strip_prefix(k.directory().as_bytes())
                .is_some_and(|s| s.starts_with(b"/") && s.len() > 1)
        })
}
fn usage(kind: Option<Kind>) -> Usage {
    Usage {
        mod_file: kind == Some(Kind::Mod),
        resourcepack: kind == Some(Kind::Resourcepack),
        shaderpack: kind == Some(Kind::Shaderpack),
        ..Usage::default()
    }
}
/// Modpack paths preserve the original typed bytes; URL transport remains String.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct File {
    pub path: MetadataBytes,
    pub url: String,
    pub fallback_url: Option<String>,
    pub sha1: String,
    pub size: u64,
    pub usage: Usage,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Plan {
    pub version_id: String,
    pub source: crate::metadata::Source,
    pub target: Target,
    pub files: Vec<File>,
    pub classpath: Vec<String>,
    pub native_extractions: Vec<crate::plan::NativeExtraction>,
    pub asset_projections: Vec<crate::plan::AssetProjection>,
    pub total_download_size: u64,
    pub java_major_version: u16,
    pub loader: String,
}
impl Plan {
    pub(crate) fn execution_files(&self) -> Vec<crate::install::ByteFile> {
        self.files
            .iter()
            .map(|f| crate::install::ByteFile {
                path: f.path.as_bytes().to_vec().into(),
                url: f.url.clone(),
                fallback_url: f.fallback_url.clone(),
                sha1: f.sha1.clone(),
                size: f.size,
            })
            .collect()
    }
}
#[derive(Debug)]
pub struct Downloads {
    pub files: Vec<File>,
    pub entries: Vec<EntryRecord<crate::content::ListedPath>>,
    pub skipped: usize,
}
impl Downloads {
    /// Input must have completed Mrpack::parse/validate, including hashes and URLs.
    pub fn mrpack(pack: &Mrpack) -> Self {
        let mut result = Self {
            files: vec![],
            entries: vec![],
            skipped: 0,
        };
        for f in &pack.files {
            if !f.ships_to_client() {
                result.skipped += 1;
                continue;
            }
            let sha1 =
                String::from_utf8(f.hashes.sha1.as_bytes().to_vec()).expect("validated ASCII SHA1");
            let k = kind(f.path.as_bytes());
            result.files.push(File {
                path: f.path.clone(),
                url: f.downloads[0].clone(),
                fallback_url: f.downloads.get(1).cloned(),
                sha1: sha1.clone(),
                size: f.size,
                usage: usage(k),
            });
            if let Some(kind) = k {
                let ids = schema::modrinth_ids(&f.downloads[0]);
                result.entries.push(EntryRecord {
                    kind,
                    file: crate::content::ListedPath(f.path.as_bytes().to_vec()),
                    sha1: sha1.clone(),
                    size: f.size,
                    source: Source {
                        provider: if ids.is_some() {
                            Provider::Modrinth
                        } else {
                            Provider::Manual
                        },
                        project_id: ids.map(|x| x.0.into()),
                        version_id: ids.map(|x| x.1.into()),
                        slug: None,
                    },
                    enabled: true,
                    as_dependency: false,
                })
            }
        }
        result
    }
    pub fn plan(&self, game_version: &str) -> Result<Plan, Error> {
        let total_download_size = self.files.iter().try_fold(0u64, |n, f| {
            n.checked_add(f.size)
                .ok_or(Error::from("DownloadSizeOverflow"))
        })?;
        Ok(Plan {
            version_id: game_version.into(),
            source: crate::metadata::Source::Official,
            target: Target::host().map_err(|e| Error(e.name().into()))?,
            files: self.files.clone(),
            classpath: vec![],
            native_extractions: vec![],
            asset_projections: vec![],
            total_download_size,
            java_major_version: 0,
            loader: "vanilla".into(),
        })
    }
}
/// Provider injection holds keys in the caller, not in plans, registry, or pack state.
pub trait CurseforgeProvider {
    fn project(&mut self, id: u32) -> Result<Project, Error>;
    fn file(&mut self, project: u32, file: u32) -> Result<ProviderFile, Error>;
    fn download_url(&mut self, project: u32, file: u32) -> Result<Option<String>, Error>;
}
pub struct Project {
    pub class_id: u32,
    pub slug: String,
}
pub struct ProviderFile {
    pub id: u32,
    pub project: u32,
    pub name: MetadataBytes,
    pub sha1: String,
    pub size: u64,
    pub url: Option<String>,
}
impl Downloads {
    pub fn curseforge(
        pack: &Curseforge,
        provider: &mut impl CurseforgeProvider,
    ) -> Result<Self, Error> {
        let mut result = Self {
            files: vec![],
            entries: vec![],
            skipped: 0,
        };
        let mut projects = std::collections::HashMap::new();
        let mut paths = std::collections::HashSet::new();
        for r in &pack.files {
            if !r.required {
                result.skipped += 1;
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(e) = projects.entry(r.project) {
                let p = provider.project(r.project)?;
                let k = match p.class_id {
                    6 => Kind::Mod,
                    12 => Kind::Resourcepack,
                    6552 => Kind::Shaderpack,
                    _ => return Err("UnsupportedProjectType".into()),
                };
                e.insert((k, p.slug));
            }
            let (kind, slug) = &projects[&r.project];
            let f = provider.file(r.project, r.file)?;
            if f.project != r.project {
                return Err("CurseforgeFileProjectMismatch".into());
            }
            let url = match f.url {
                Some(u) => Some(u),
                None => provider.download_url(r.project, f.id)?,
            }
            .ok_or(Error::from("CurseforgeDownloadUnavailable"))?;
            let mut path = kind.directory().as_bytes().to_vec();
            path.push(b'/');
            path.extend_from_slice(f.name.as_bytes());
            if !paths.insert(path.clone()) {
                return Err("DuplicateModpackFile".into());
            }
            result.files.push(File {
                path: path.clone().into(),
                url,
                fallback_url: None,
                sha1: f.sha1.clone(),
                size: f.size,
                usage: usage(Some(*kind)),
            });
            result.entries.push(EntryRecord {
                kind: *kind,
                file: crate::content::ListedPath(path),
                sha1: f.sha1,
                size: f.size,
                source: Source {
                    provider: Provider::Curseforge,
                    project_id: Some(r.project.to_string()),
                    version_id: Some(r.file.to_string()),
                    slug: Some(slug.clone()),
                },
                enabled: true,
                as_dependency: false,
            });
        }
        Ok(result)
    }
}
/// Each override directory has independent count and byte budgets, as in Zig.
/// Callback must atomically replace a private mutable file; never write through a CAS hardlink.
pub fn overrides_bytes(
    bytes: &[u8],
    directory: &str,
    write: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<usize, Error> {
    overrides_directory_bytes(bytes, directory.as_bytes(), write)
}

/// Byte-directory core; String-directory entry points preserve their existing contract.
pub(crate) fn overrides_directory_bytes(
    bytes: &[u8],
    directory: &[u8],
    mut write: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<usize, Error> {
    let mut prefix = directory.to_vec();
    prefix.push(b'/');
    let mut it = super::archive::Entries::new(bytes)?;
    let mut count = 0;
    let mut total = 0u64;
    while let Some(e) = it.next_entry()? {
        let Some(relative) = override_relative(e.name, &prefix)? else {
            continue;
        };
        if count >= 8192 {
            return Err("TooManyModpackOverrides".into());
        }
        let data = super::archive::read(bytes, &e, 64 * 1024 * 1024)?;
        total = total
            .checked_add(data.len() as u64)
            .ok_or(Error::from("ModpackOverridesTooLarge"))?;
        if total > 512 * 1024 * 1024 {
            return Err("ModpackOverridesTooLarge".into());
        }
        write(relative, &data)?;
        count += 1;
    }
    Ok(count)
}

pub fn overrides(
    bytes: &[u8],
    directory: &str,
    mut write: impl FnMut(&str, &[u8]) -> Result<(), Error>,
) -> Result<usize, Error> {
    overrides_bytes(bytes, directory, |path, data| {
        write(
            std::str::from_utf8(path).map_err(|_| Error::from("UnsafePath"))?,
            data,
        )
    })
}

/// Stream overrides directly from a seekable ZIP archive, enforcing per-file
/// and total byte ceilings while skipping safe empty directory records.
pub(crate) fn stream_overrides_directory_bytes<R: std::io::Read + std::io::Seek>(
    archive: &mut super::archive::FileArchive<R>,
    directory: &[u8],
    mut write: impl FnMut(
        &[u8],
        &mut dyn FnMut(&mut dyn std::io::Write) -> Result<u64, Error>,
    ) -> Result<(), Error>,
) -> Result<usize, Error> {
    let mut prefix = directory.to_vec();
    prefix.push(b'/');
    let mut cursor = archive.cursor();
    let mut count = 0usize;
    let mut total = 0u64;
    while let Some(e) = archive.next_entry(&mut cursor)? {
        let Some(stripped) = e.name.strip_prefix(prefix.as_slice()) else {
            continue;
        };
        if stripped.is_empty() {
            continue;
        }
        if stripped.ends_with(b"/") {
            let dir = &stripped[..stripped.len() - 1];
            schema::relative_path_bytes(dir)?;
            if dir.len() > 512 {
                return Err("InvalidModpackOverride".into());
            }
            if e.size != 0 || e.compressed > 16 {
                return Err("UnsafePath".into());
            }
            continue;
        }
        let Some(relative) = override_relative(&e.name, &prefix)? else {
            continue;
        };
        if count >= MAX_OVERRIDE_COUNT {
            return Err("TooManyModpackOverrides".into());
        }
        if e.size > MAX_OVERRIDE_FILE_BYTES {
            return Err("ZipEntryTooLarge".into());
        }
        total = total
            .checked_add(e.size)
            .ok_or(Error::from("ModpackOverridesTooLarge"))?;
        if total > MAX_OVERRIDES_TOTAL_BYTES {
            return Err("ModpackOverridesTooLarge".into());
        }
        let entry = e.clone();
        write(relative, &mut |dst| {
            archive.stream_entry(&entry, MAX_OVERRIDE_FILE_BYTES, dst)
        })?;
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod rebuilt_path_tests {
    use super::*;
    #[test]
    fn parsed_schema_preserves_executor_fields_and_plan_overflow_guard() {
        let pack=Mrpack::parse(br#"{"formatVersion":1,"game":"minecraft","name":"fixture","files":[{"path":[109,111,100,115,47,255],"hashes":{"sha1":"1111111111111111111111111111111111111111"},"downloads":["https://example.test/a","https://example.test/b"],"fileSize":1}],"dependencies":{"minecraft":"1.21"}}"#).unwrap();
        let mut d = Downloads::mrpack(&pack);
        let p = d.plan("1.21").unwrap();
        let f = p.execution_files();
        assert_eq!(f[0].path.as_ref(), b"mods/\xff");
        assert_eq!(f[0].url, p.files[0].url);
        assert_eq!(f[0].fallback_url, p.files[0].fallback_url);
        assert_eq!(f[0].sha1, p.files[0].sha1);
        assert_eq!(f[0].size, p.files[0].size);
        assert!(p.files[0].usage.mod_file);
        assert_eq!(p.target, Target::host().unwrap());
        assert!(p.classpath.is_empty());
        assert!(p.native_extractions.is_empty());
        assert!(p.asset_projections.is_empty());
        // Valid schemas cannot overflow their bounded counts/sizes. Mutate a
        // fully decoded fixture solely to exercise the retained checked guard.
        d.files[0].size = u64::MAX;
        let mut next = d.files[0].clone();
        next.size = 1;
        d.files.push(next);
        assert_eq!(d.plan("1.21").unwrap_err().name(), "DownloadSizeOverflow");
    }
}

/// Select first, skip the directory record, then validate path before length/budgets.
fn override_relative<'a>(name: &'a [u8], prefix: &[u8]) -> Result<Option<&'a [u8]>, Error> {
    let Some(relative) = name.strip_prefix(prefix) else {
        return Ok(None);
    };
    if relative.is_empty() {
        return Ok(None);
    }
    schema::relative_path_bytes(relative)?;
    if relative.len() > 512 {
        return Err("InvalidModpackOverride".into());
    }
    Ok(Some(relative))
}

#[cfg(test)]
mod rebuilt_override_byte_tests {
    use super::*;
    #[test]
    fn byte_directory_selection_and_relative_validation_are_lossless() {
        // Only pure path selection/validation, never archive construction or reads.
        let raw = br#"{"manifestType":"minecraftModpack","manifestVersion":1,"name":"Pack","files":[],"minecraft":{"version":"1.20.1"},"overrides":[255,47,254]}"#;
        let pack = Pack::Curseforge(Curseforge::parse(raw).unwrap());
        assert_eq!(pack.override_directories(), vec![b"\xff/\xfe".as_slice()]);
        let mut prefix = pack.override_directories()[0].to_vec();
        prefix.push(b'/');
        assert_eq!(
            override_relative(b"\xff/\xfe/config/\xfd", &prefix).unwrap(),
            Some(b"config/\xfd".as_slice())
        );
        assert_eq!(override_relative(b"\xff/\xfe/", &prefix).unwrap(), None);
        assert_eq!(override_relative(b"other/../bad", &prefix).unwrap(), None);
        assert_eq!(
            override_relative(b"\xff/\xfe-other/config", &prefix).unwrap(),
            None
        );
        for path in [
            b"../escape".as_slice(),
            b"x/../escape",
            b"x\0",
            b"x/",
            b"x\\y",
            b"x:stream",
        ] {
            let name = [prefix.as_slice(), path].concat();
            assert_eq!(
                override_relative(&name, &prefix).unwrap_err().name(),
                "UnsafePath"
            );
        }
        for (len, error) in [(512, None), (513, Some("InvalidModpackOverride"))] {
            let name = [prefix.as_slice(), &vec![255; len]].concat();
            assert_eq!(
                override_relative(&name, &prefix).err().map(|e| e.0),
                error.map(str::to_owned)
            );
        }
        let invalid_long = [prefix.as_slice(), b"../", &vec![255; 513]].concat();
        assert_eq!(
            override_relative(&invalid_long, &prefix)
                .unwrap_err()
                .name(),
            "UnsafePath"
        );
        let default = String::from_utf8(raw.to_vec())
            .unwrap()
            .replace(",\"overrides\":[255,47,254]", "");
        assert_eq!(
            Pack::Curseforge(Curseforge::parse(default.as_bytes()).unwrap()).override_directories(),
            vec![b"overrides".as_slice()]
        );
    }
}

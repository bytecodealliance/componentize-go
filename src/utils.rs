use anyhow::{Context, Result, anyhow, bail};
use bzip2::read::BzDecoder;
use semver::{BuildMetadata, Prerelease, Version};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use tar::Archive;
use wit_parser::{
    CloneMaps, Function, Interface, Package, PackageName, Resolve, Stability, Type, TypeDef,
    TypeDefKind, World, WorldId, WorldItem,
};

pub fn dummy_wit() -> (Resolve, WorldId) {
    let mut resolve = Resolve::default();
    let world = resolve.worlds.alloc(World {
        name: "dummy-world".into(),
        imports: Default::default(),
        exports: Default::default(),
        package: Default::default(),
        docs: Default::default(),
        stability: Default::default(),
        includes: Default::default(),
        span: Default::default(),
    });
    (resolve, world)
}

// In the rare case the snapshot needs to be updated, the latest version
// can be found here: https://github.com/bytecodealliance/wasmtime/releases
const WASIP1_SNAPSHOT_ADAPT: &[u8] = include_bytes!("wasi_snapshot_preview1.reactor.wasm");

const PATCHED_GO_VERSION: Version = Version {
    major: 1,
    minor: 27,
    patch: 1,
    pre: Prerelease::EMPTY,
    build: BuildMetadata::EMPTY,
};

pub fn parse_wit(
    paths: &[impl AsRef<Path>],
    worlds: &[String],
    ignore_toml_files: bool,
    features: &[String],
    all_features: bool,
) -> Result<(Resolve, WorldId)> {
    let (paths, worlds) = &maybe_add_dependencies(paths, worlds, ignore_toml_files)?;

    // If no WIT directory was provided as a parameter and none were referenced
    // by Go packages, use ./wit by default.
    if paths.is_empty() {
        let paths = &[Path::new("wit")];
        return parse_wit(paths, worlds, ignore_toml_files, features, all_features);
    }
    debug_assert!(!paths.is_empty(), "The paths should not be empty");

    let mut resolve = Resolve {
        all_features,
        ..Default::default()
    };
    for features in features {
        for feature in features
            .split(',')
            .flat_map(|s| s.split_whitespace())
            .filter(|f| !f.is_empty())
        {
            resolve.features.insert(feature.to_string());
        }
    }

    let packages = paths
        .iter()
        .map(|path| {
            // Consolidates if the same package is referenced in multiple worlds
            let mut tmp = Resolve {
                all_features,
                features: resolve.features.clone(),
                ..Default::default()
            };
            let (pkg, _files) = tmp.push_path(path)?;
            let consolidated = resolve.merge(tmp)?;
            Ok(consolidated.packages[pkg.index()])
        })
        .collect::<Result<Vec<_>>>()?;

    let worlds = worlds
        .iter()
        .map(|world| {
            packages
                .iter()
                .find_map(|&pkg| resolve.select_world(&[pkg], Some(world)).ok())
                .ok_or_else(|| {
                    anyhow!("no world named `{world}` found in any of the loaded WIT packages")
                })
        })
        .collect::<Result<Vec<_>>>()?;

    let world = match &worlds[..] {
        [] => packages
            .iter()
            .find_map(|&pkg| resolve.select_world(&[pkg], None).ok())
            .ok_or_else(|| anyhow!("no default world found in any of the loaded WIT packages"))?,
        &[world] => world,
        worlds => {
            let union_package = resolve.packages.alloc(Package {
                name: PackageName {
                    namespace: "componentize-go".into(),
                    name: "union".into(),
                    version: None,
                },
                docs: Default::default(),
                interfaces: Default::default(),
                worlds: Default::default(),
            });

            let union_world = resolve.worlds.alloc(World {
                name: "union".into(),
                imports: Default::default(),
                exports: Default::default(),
                package: Some(union_package),
                docs: Default::default(),
                stability: Stability::Unknown,
                includes: Default::default(),
                span: Default::default(),
            });

            resolve.packages[union_package]
                .worlds
                .insert("union".into(), union_world);

            for &world in worlds {
                resolve.merge_worlds(world, union_world, &mut CloneMaps::default())?;
            }

            union_world
        }
    };

    Ok((resolve, world))
}

/// Unless `ignore_toml_files` is `true`, use `go list` to search the current
/// module and its dependencies for any `componentize-go.toml` files.  The WIT
/// path and/or world specified in each such file will be added to the
/// respective list and returned.
fn maybe_add_dependencies(
    paths: &[impl AsRef<Path>],
    worlds: &[String],
    ignore_toml_files: bool,
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let mut paths = paths
        .iter()
        .map(|v| PathBuf::from(v.as_ref()))
        .collect::<BTreeSet<_>>();
    let mut worlds = worlds.iter().cloned().collect::<BTreeSet<_>>();
    // Only add worlds from `componentize-go.toml` files if none were specified
    // explicitly via the CLI:
    let add_worlds = worlds.is_empty();

    if !ignore_toml_files && Path::new("go.mod").exists() {
        let output = Command::new("go")
            .args(["list", "-mod=readonly", "-m", "-f", "{{.Dir}}", "all"])
            .output()?;
        if !output.status.success() {
            bail!(
                "`go list` failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        #[derive(Deserialize)]
        struct ComponentizeGoConfig {
            #[serde(default)]
            worlds: Vec<String>,
            #[serde(default)]
            wit_paths: Vec<String>,
        }

        for module in String::from_utf8(output.stdout)?.lines() {
            let module = PathBuf::from(module);
            if let Ok(manifest) = fs::read_to_string(module.join("componentize-go.toml")) {
                let config = toml::from_str::<ComponentizeGoConfig>(&manifest)?;
                if add_worlds {
                    worlds.extend(config.worlds);
                }
                paths.extend(config.wit_paths.into_iter().map(|v| module.join(v)));
            }
        }
    }

    Ok((paths.into_iter().collect(), worlds.into_iter().collect()))
}

// Converts a relative path to an absolute path.
pub fn make_path_absolute(p: &Path) -> Result<PathBuf> {
    if p.is_relative() {
        Ok(std::env::current_dir()?.join(p))
    } else {
        Ok(p.to_owned())
    }
}

pub fn embed_wit(wasm_file: &Path, resolve: &Resolve, world: WorldId) -> Result<()> {
    let mut wasm = fs::read(wasm_file)?;
    wit_component::embed_component_metadata(
        &mut wasm,
        resolve,
        world,
        wit_component::StringEncoding::UTF8,
        // Disabled to keep full versioned interface names (e.g. `wasi:cli/exit@0.2.1`)
        // rather than semver-canonical ones (e.g. `wasi:cli/exit@0.2`).
        false,
    )?;
    fs::write(wasm_file, wasm).context(format!("failed to write '{}'", wasm_file.display()))?;
    Ok(())
}

/// Update the wasm module to use the current component model ABI.
pub fn module_to_component(wasm_file: &Path, adapt_file: Option<&Path>) -> Result<()> {
    let wasm: Vec<u8> = fs::read(wasm_file)?;

    let mut encoder = wit_component::ComponentEncoder::default();
    encoder.validate(true);
    encoder.module(&wasm)?;
    let adapt_bytes = if let Some(adapt) = adapt_file {
        fs::read(adapt)
            .with_context(|| format!("failed to read adapt file '{}'", adapt.display()))?
    } else {
        WASIP1_SNAPSHOT_ADAPT.to_vec()
    };
    encoder.adapter("wasi_snapshot_preview1", &adapt_bytes)?;

    let bytes = encoder
        .encode()
        .context("failed to encode component from module")?;

    fs::write(wasm_file, bytes).context(format!("failed to write `{}`", wasm_file.display()))?;

    Ok(())
}

/// Ensure that the Go version is compatible with the embedded Wasm tooling.
pub fn check_go_version(go_path: &Path) -> Result<()> {
    let output = Command::new(go_path).arg("version").output()?;

    if !output.status.success() {
        bail!(
            "'go version' command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let version_string = String::from_utf8(output.stdout)?;
    let semver = parse_go_version(&version_string)?;
    if !semver.ge(&PATCHED_GO_VERSION) {
        bail!(
            "Go version is not valid. Expected '^{PATCHED_GO_VERSION}', found '{}.{}.{}'",
            semver.major,
            semver.minor,
            semver.patch,
        )
    }

    Ok(())
}

fn parse_go_version(version_str: &str) -> Result<Version> {
    let version_regex = regex::Regex::new(r"go(\d+)\.(\d+)\.(\d+)").unwrap();
    let semver = version_regex
        .captures(version_str)
        .map(|caps| Version {
            major: caps[1].parse::<u64>().unwrap(),
            minor: caps[2].parse::<u64>().unwrap(),
            patch: caps[3].parse::<u64>().unwrap(),
            pre: Prerelease::EMPTY,
            build: BuildMetadata::EMPTY,
        })
        .ok_or(anyhow!("Failed to parse Go version from: {version_str}"))?;

    Ok(semver)
}

// go_root() returns `None` if the `go` binary cannot be executed or does not return a valid `GOROOT`.
fn go_root(go: &Path) -> Option<PathBuf> {
    let output = Command::new(go).args(["env", "GOROOT"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let root = String::from_utf8(output.stdout).ok()?;
    let root = root.trim();
    if root.is_empty() {
        None
    } else {
        Some(PathBuf::from(root))
    }
}

fn check_go_async_support(go: &Path) -> Option<()> {
    fs::read_to_string(
        go_root(go)?
            .join("src")
            .join("runtime")
            .join("lock_wasip1.go"),
    )
    .ok()?
    .contains("wasiOnIdle")
    .then_some(())
}

fn world_needs_async(resolve: &Resolve, world: WorldId) -> bool {
    fn typedef_needs_async(resolve: &Resolve, ty: &TypeDef) -> bool {
        match &ty.kind {
            TypeDefKind::Record(v) => v.fields.iter().any(|v| type_needs_async(resolve, v.ty)),
            TypeDefKind::Tuple(v) => v.types.iter().any(|&v| type_needs_async(resolve, v)),
            TypeDefKind::Variant(v) => v
                .cases
                .iter()
                .any(|v| v.ty.map(|v| type_needs_async(resolve, v)).unwrap_or(false)),
            &TypeDefKind::Type(v)
            | &TypeDefKind::Option(v)
            | &TypeDefKind::List(v)
            | &TypeDefKind::FixedLengthList(v, _) => type_needs_async(resolve, v),
            TypeDefKind::Result(v) => {
                v.ok.map(|v| type_needs_async(resolve, v)).unwrap_or(false)
                    || v.err.map(|v| type_needs_async(resolve, v)).unwrap_or(false)
            }
            &TypeDefKind::Map(k, v) => type_needs_async(resolve, k) || type_needs_async(resolve, v),
            TypeDefKind::Future(_) | TypeDefKind::Stream(_) => true,
            TypeDefKind::Resource
            | TypeDefKind::Handle(_)
            | TypeDefKind::Flags(_)
            | TypeDefKind::Enum(_) => false,
            TypeDefKind::Unknown => unreachable!(),
        }
    }

    fn type_needs_async(resolve: &Resolve, ty: Type) -> bool {
        match ty {
            Type::Bool
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::S8
            | Type::S16
            | Type::S32
            | Type::S64
            | Type::F32
            | Type::F64
            | Type::Char
            | Type::String
            | Type::ErrorContext => false,
            Type::Id(id) => typedef_needs_async(resolve, &resolve.types[id]),
        }
    }

    let function_needs_async = |fun: &Function| {
        fun.kind.is_async()
            || fun.params.iter().any(|v| type_needs_async(resolve, v.ty))
            || fun
                .result
                .map(|ty| type_needs_async(resolve, ty))
                .unwrap_or(false)
    };

    let interface_needs_async = |interface: &Interface| {
        interface
            .types
            .values()
            .any(|&id| type_needs_async(resolve, Type::Id(id)))
            || interface.functions.values().any(function_needs_async)
    };

    let world = &resolve.worlds[world];
    world
        .imports
        .values()
        .chain(world.exports.values())
        .any(|item| {
            match item {
                &WorldItem::Interface { id, .. } => {
                    if interface_needs_async(&resolve.interfaces[id]) {
                        return true;
                    }
                }
                WorldItem::Function(fun) => {
                    if function_needs_async(fun) {
                        return true;
                    }
                }
                &WorldItem::Type { id, .. } => {
                    if type_needs_async(resolve, Type::Id(id)) {
                        return true;
                    }
                }
            }
            false
        })
}

/// Compute the `go build` tags derived from the given world:
/// `componentizego_async`, when the world uses async features.
pub fn world_build_tags(resolve: &Resolve, world: WorldId) -> Vec<String> {
    if world_needs_async(resolve, world) {
        vec!["componentizego_async".to_string()]
    } else {
        Vec::new()
    }
}

/// The `-tags` argument to pass on the `go build`/`go test` command line, or
/// `None` if there are no tags to pass.
///
/// Go reads `GOFLAGS` from the environment, but a `-tags` flag passed on the
/// command line overrides any `-tags` in `GOFLAGS`.  Since componentize-go
/// passes its own `-tags` flag, any user-specified tags in `GOFLAGS` are
/// parsed out and merged here so that they survive.
pub fn go_tags_arg(tags: &[String]) -> Option<String> {
    let merged = merge_build_tags(std::env::var("GOFLAGS").ok().as_deref(), tags);
    if merged.is_empty() {
        None
    } else {
        Some(format!("-tags={}", merged.join(",")))
    }
}

/// Merge any build tags found in a `GOFLAGS` value with `tags`, returning a
/// deduplicated list.
fn merge_build_tags(goflags: Option<&str>, tags: &[String]) -> Vec<String> {
    let mut merged = goflags.map(goflags_tags).unwrap_or_default();
    for tag in tags {
        if !merged.contains(tag) {
            merged.push(tag.clone());
        }
    }
    merged
}

/// Extract the values of any `-tags` flags in a `GOFLAGS` value.
///
/// `GOFLAGS` is a space-separated list of flags, each of which must begin
/// with `-` or `--` and must use the `-flag=value` form if it takes a value.
fn goflags_tags(goflags: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for flag in goflags.split_whitespace() {
        let Some(flag) = flag.strip_prefix('-') else {
            continue;
        };
        let flag = flag.strip_prefix('-').unwrap_or(flag);
        if let Some(value) = flag.strip_prefix("tags=") {
            for tag in value.split(',') {
                let tag = tag.trim();
                if !tag.is_empty() && !tags.iter().any(|t| t == tag) {
                    tags.push(tag.to_string());
                }
            }
        }
    }
    tags
}

/// Returns true if a patched Go matching `PATCHED_GO_VERSION` is already installed in `dir`.
fn patched_go_is_current(dir: &Path) -> bool {
    fs::read_to_string(dir.join("VERSION"))
        .ok()
        .and_then(|v| parse_go_version(&v).ok())
        .is_some_and(|installed| installed == PATCHED_GO_VERSION)
}

pub fn install_go(
    url: Option<String>,
    timeout: Option<Duration>,
    cache_dir: Option<PathBuf>,
    quiet: bool,
) -> Result<PathBuf> {
    // Determine OS and architecture
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        bad_os => panic!("OS not supported: {bad_os}"),
    };

    // Map to Go's naming conventions
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        bad_arch => panic!("ARCH not supported: {bad_arch}"),
    };

    let cache_dir = &cache_dir.unwrap_or({
        let Some(cache_dir) = dirs::cache_dir() else {
            bail!("unable to determine cache directory for current user");
        };
        cache_dir.join("componentize-go").join("v3")
    });

    let name = &format!("go-{os}-{arch}-bootstrap");
    let dir = cache_dir.join(name);
    let bin = dir.join("bin").join("go");

    fs::create_dir_all(cache_dir)?;

    // Grab a lock to avoid concurrent downloads
    let lock_file = File::create(cache_dir.join("lock"))?;
    lock_file.lock()?;

    if bin.exists() && !patched_go_is_current(&dir) {
        if !quiet {
            eprintln!(
                "Cached patched Go at {} is not version {PATCHED_GO_VERSION}; removing and re-downloading...",
                dir.display()
            );
        }
        std::fs::remove_dir_all(dir)?;
    }

    if !bin.exists() {
        let url = url.unwrap_or(format!(
            "https://github.com/dicej/go/releases/download/go{PATCHED_GO_VERSION}-wasi-on-idle-v2/{name}.tbz"
        ));

        // Provide a generous timeout window for users with slow internet
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(timeout.unwrap_or(Duration::from_mins(10)))
            .build()?;

        if !quiet {
            eprintln!("Downloading patched Go from {url}.");
        }

        let content = (|| -> Result<_> {
            client
                .get(&url)
                .send()
                .with_context(|| format!("failed to connect to {url}"))?
                .error_for_status()
                .with_context(|| format!("server returned an error status for {url}"))?
                .bytes()
                .with_context(|| format!("download of {url} was interrupted"))
        })()
        .context("failed to install patched version of Go\n\nRun `componentize-go install-go` to try again")?;

        if !quiet {
            eprintln!("Extracting patched Go to {}.", cache_dir.display());
        }
        Archive::new(BzDecoder::new(Cursor::new(content))).unpack(cache_dir)?;
    }

    Ok(bin)
}

pub fn pick_go(
    resolve: &Resolve,
    world: WorldId,
    go_path: Option<&Path>,
    quiet: bool,
) -> Result<PathBuf> {
    let go = match go_path {
        Some(p) => Some(make_path_absolute(p)?),
        None => which::which("go").ok(),
    };

    if let Some(go) = go {
        if world_needs_async(resolve, world) && check_go_async_support(&go).is_none() {
            if !quiet {
                eprintln!(
                    "Note: {} does not support async operation; will use downloaded version.\n\
                 See https://github.com/golang/go/pull/76775 for details.",
                    go.display()
                )
            }
        } else if check_go_version(&go).is_err() {
            if !quiet {
                eprintln!(
                    "Note: {} is not a compatible version of Go; will use downloaded version.",
                    go.display()
                );
            }
        } else {
            return Ok(go);
        }
    } else {
        if !quiet {
            eprintln!("Note: `go` command not found; will use downloaded version.");
        }
    }

    let bin = install_go(None, None, None, quiet)?;
    check_go_version(&bin)?;
    check_go_async_support(&bin).ok_or_else(|| anyhow!("downloaded Go does not support async"))?;

    if !quiet {
        eprintln!("Using {}.", bin.display());
    }

    Ok(bin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    fn resolve_world(wit: &str) -> (Resolve, WorldId) {
        let mut resolve = Resolve::default();
        let pkg = resolve.push_str("test.wit", wit).unwrap();
        let world = resolve.select_world(&[pkg], None).unwrap();
        (resolve, world)
    }

    #[test]
    fn test_world_build_tags_sync_world() {
        let (resolve, world) = resolve_world(
            "package bca:component-go@0.2.0;\n\
             world wasip2 {\n\
               import log: func(message: string);\n\
             }",
        );
        assert_eq!(world_build_tags(&resolve, world), Vec::<String>::new());
    }

    #[test]
    fn test_world_build_tags_async_world() {
        let (resolve, world) = resolve_world(
            "package bca:component-go@0.2.0;\n\
             world wasip3 {\n\
               import download: func(url: string) -> stream<u8>;\n\
             }",
        );
        assert_eq!(world_build_tags(&resolve, world), ["componentizego_async"]);
    }

    #[test]
    fn test_goflags_tags() {
        assert_eq!(goflags_tags(""), Vec::<String>::new());
        assert_eq!(goflags_tags("-mod=mod -trimpath"), Vec::<String>::new());
        assert_eq!(goflags_tags("-tags=custom"), ["custom"]);
        assert_eq!(
            goflags_tags("-mod=mod -tags=custom,debug -trimpath"),
            ["custom", "debug"]
        );
        // Double-dash form and repeated flags are merged and deduplicated
        assert_eq!(goflags_tags("--tags=a,b -tags=b,c"), ["a", "b", "c"]);
        // Empty entries are dropped
        assert_eq!(goflags_tags("-tags=a,,b,"), ["a", "b"]);
        // A bare `tags=...` word (no leading dash) is not a flag
        assert_eq!(goflags_tags("tags=a"), Vec::<String>::new());
    }

    #[test]
    fn test_merge_build_tags() {
        let ours = ["componentizego_async".to_string()];
        // No GOFLAGS: just our tags
        assert_eq!(merge_build_tags(None, &ours), ["componentizego_async"]);
        // GOFLAGS without -tags: just our tags
        assert_eq!(
            merge_build_tags(Some("-trimpath"), &ours),
            ["componentizego_async"]
        );
        // User tags come first, ours are appended
        assert_eq!(
            merge_build_tags(Some("-tags=custom,debug"), &ours),
            ["custom", "debug", "componentizego_async"]
        );
        // Duplicates between GOFLAGS and our tags are removed
        assert_eq!(
            merge_build_tags(Some("-tags=componentizego_async,debug"), &ours),
            ["componentizego_async", "debug"]
        );
        // Nothing at all
        assert_eq!(merge_build_tags(None, &[]), Vec::<String>::new());
    }

    #[test]
    fn test_install_go_times_out_on_stalled_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // Accept the connection but never write a response
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            // Read the request, then idle for 60s
            let _ = stream.read(&mut buf);
            thread::sleep(Duration::from_secs(60));
        });

        let url = format!("http://{addr}/go.tbz");
        let result = install_go(
            Some(url),
            Some(Duration::from_secs(1)),
            Some(std::env::temp_dir()),
            false,
        );
        assert!(result.is_err());

        let err_str = format!("{result:?}");

        // Make sure it's actually a timeout error
        assert!(err_str.contains("operation timed out"));
        // Make sure the instruction redirecting the user is present
        assert!(err_str.contains("Run `componentize-go install-go` to try again"));
    }
}

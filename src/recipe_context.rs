//! The Dagger module a build calls, loaded so its cache volumes outlive one commit.
//!
//! Dagger keys every `cacheVolume` a module creates by a namespace derived from
//! the module's context directory. A module loaded with `Directory.asModule` over
//! the whole source tree therefore gets a new namespace, and empty cache volumes,
//! for every commit. The session instead loads the module from its recipe files
//! only (`dagger.json`, the SDK source directory, declared includes and local
//! dependencies) plus a file naming the build's cache scope: tenant, project and
//! branch. Its cache volumes then persist until the recipe changes, and no other
//! project, tenant or branch can name them. Arguments with a default path, which
//! Dagger would read from the whole context, are passed from the full source.
//!
//! Persistent caches are only safe for a recipe that never reuses stale output:
//! Dagger gives Git checkouts a 1970 mtime, and mtime-based tools such as cargo
//! then take a changed first-party file for an unchanged one. A recipe declares
//! that it guards this with `"releases": {"caches": "freshness-guarded"}` in its
//! `dagger.json`. Any other recipe keeps the whole source as its context, so its
//! caches stay per commit: cold, never stale.
use dagger_sdk::{Directory, DirectoryAsModuleOpts, DirectoryWithDirectoryOpts, Module, Query};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    error::Error,
    path::{Component, Path},
};

/// Where the cache scope is written in the module's context directory.
const SCOPE_FILE: &str = ".releases/cache-scope.json";

/// The builds that may share a recipe's Dagger cache volumes.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CacheScope {
    pub tenant_id: String,
    pub project_id: String,
    pub branch_ref: String,
}

/// The only `releases.caches` value: the recipe keeps cached output fresh.
const GUARDED: &str = "freshness-guarded";

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ReleasesConfig {
    caches: String,
}

#[derive(Deserialize)]
struct ModuleConfig {
    #[serde(default)]
    releases: Option<ReleasesConfig>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    dependencies: Vec<DependencyConfig>,
}

#[derive(Deserialize)]
struct DependencyConfig {
    source: String,
}

/// A module of the build's source. When its caches persist, it is loaded from its
/// recipe files and its default paths read the full source.
pub struct RecipeModule {
    pub module: Module,
    persistent: Option<(Directory, String)>,
}

/// Whether the module's config declares freshness-guarded caches.
fn guarded(config: &[u8]) -> Result<bool, Box<dyn Error>> {
    let config: ModuleConfig = serde_json::from_slice(config)?;
    match config.releases {
        None => Ok(false),
        Some(releases) if releases.caches == GUARDED => Ok(true),
        Some(_) => Err(format!("dagger.json releases.caches must be \"{GUARDED}\"").into()),
    }
}

/// `path` under the module's source root `root`, as a context-relative path.
fn under(root: &str, path: &str) -> Option<String> {
    let joined = Path::new(root).join(path);
    let mut parts: Vec<&str> = Vec::new();
    for component in joined.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

/// The context paths a module loads, as Dagger loads a local module's context:
/// its config, its SDK source directory, its includes and its local dependencies.
/// `local` says whether a dependency source names a directory of this checkout.
fn recipe_paths(
    config: &[u8],
    root: &str,
    local: impl Fn(&str) -> bool,
) -> Result<Vec<String>, Box<dyn Error>> {
    let config: ModuleConfig = serde_json::from_slice(config)?;
    let escape = || format!("module path escapes the source of {root}");
    let mut paths = vec![under(root, "dagger.json").ok_or_else(escape)?];
    // A module whose code sits at its root loads the whole root, as Dagger does.
    paths.push(under(root, config.source.as_deref().unwrap_or(".")).ok_or_else(escape)?);
    for pattern in &config.include {
        let (negated, path) = match pattern.strip_prefix('!') {
            Some(path) => ("!", path),
            None => ("", pattern.as_str()),
        };
        paths.push(format!(
            "{negated}{}",
            under(root, path).ok_or_else(escape)?
        ));
    }
    for dependency in &config.dependencies {
        if let Some(path) = under(root, &dependency.source).filter(|path| local(path)) {
            paths.push(path);
        }
    }
    Ok(if paths.iter().any(|path| path == ".") {
        vec!["**".into()]
    } else {
        paths
    })
}

/// Load the module at `module_path` (`root` within `source`) for this cache scope.
pub fn load(
    client: &Query,
    source: Directory,
    checkout: &Path,
    module_path: &Path,
    root: &str,
    scope: &CacheScope,
) -> Result<RecipeModule, Box<dyn Error>> {
    let root = under("", root).ok_or("module path escapes the source")?;
    let config = std::fs::read(module_path.join("dagger.json"))?;
    if !guarded(&config)? {
        let module = source.as_module_opts(DirectoryAsModuleOpts {
            source_root_path: Some(&root),
        });
        return Ok(RecipeModule {
            module,
            persistent: None,
        });
    }
    let paths = recipe_paths(&config, &root, |path| checkout.join(path).is_dir())?;
    let context = client
        .directory()
        .with_directory_opts(
            ".",
            source.clone(),
            DirectoryWithDirectoryOpts {
                include: Some(paths.iter().map(String::as_str).collect()),
                exclude: None,
                gitignore: None,
                owner: None,
                permissions: None,
            },
        )
        .with_new_file(SCOPE_FILE, serde_json::to_string(scope)?);
    let module = context.as_module_opts(DirectoryAsModuleOpts {
        source_root_path: Some(&root),
    });
    Ok(RecipeModule {
        module,
        persistent: Some((source, root)),
    })
}

fn normalized(name: &str) -> String {
    name.chars()
        .filter(|c| *c != '-' && *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// The context-relative path of a default path: absolute paths start at the
/// context root, others at the module's source root.
fn default_location(root: &str, default_path: &str) -> Option<String> {
    match default_path.strip_prefix('/') {
        Some(path) => under("", path),
        None => under(root, default_path),
    }
}

impl RecipeModule {
    /// Directory and File arguments of `function` with a default path that the call
    /// does not set (`given`, normalized names), each read from the full source.
    pub async fn default_arguments(
        &self,
        client: &Query,
        function: &str,
        given: &BTreeSet<String>,
    ) -> Result<Vec<(String, dagger_sdk::Id)>, Box<dyn Error>> {
        let Some((source, root)) = &self.persistent else {
            return Ok(Vec::new());
        };
        let main = normalized(&self.module.name().await?);
        let mut found = None;
        for object in self.module.objects().await? {
            if normalized(&object.name().await?) == main {
                for candidate in object.as_object().functions().await? {
                    if normalized(&candidate.name().await?) == normalized(function) {
                        found = Some(candidate);
                    }
                }
            }
        }
        let function = found.ok_or("module has no such function")?;
        let mut arguments = Vec::new();
        for argument in function.args().await? {
            let name = argument.name().await?;
            let default_path = argument.default_path().await?;
            if default_path.is_empty() || given.contains(&normalized(&name)) {
                continue;
            }
            let location =
                default_location(root, &default_path).ok_or("default path escapes the source")?;
            let id = match argument.type_def().name().await?.as_str() {
                "Directory" => {
                    let ignore = argument.ignore().await?;
                    client
                        .directory()
                        .with_directory_opts(
                            ".",
                            source.directory(location),
                            DirectoryWithDirectoryOpts {
                                exclude: Some(ignore.iter().map(String::as_str).collect()),
                                include: None,
                                gitignore: None,
                                owner: None,
                                permissions: None,
                            },
                        )
                        .id()
                        .await?
                }
                "File" => source.file(location).id().await?,
                _ => {
                    return Err(
                        "default path on an argument that is not a Directory or File".into(),
                    );
                }
            };
            arguments.push((name, id));
        }
        Ok(arguments)
    }
}

pub fn given_names<'a>(names: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
    names.map(|name| normalized(name)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_guarded_recipe_keeps_its_caches() {
        assert!(!guarded(br#"{"name":"m","source":".dagger"}"#).unwrap());
        assert!(guarded(br#"{"name":"m","releases":{"caches":"freshness-guarded"}}"#).unwrap());
        assert!(guarded(br#"{"name":"m","releases":{"caches":"yes"}}"#).is_err());
    }

    #[test]
    fn recipe_context_holds_only_recipe_files() {
        let config = br#"{"name":"adam-build","sdk":{"source":"python"},"source":".dagger",
            "include":["scripts/*.py","!scripts/local.py"],
            "dependencies":[{"name":"lib","source":"../shared/lib"},
                            {"name":"remote","source":"github.com/org/repo/mod@v1"}]}"#;
        let paths = recipe_paths(config, "build", |path| path == "shared/lib").unwrap();
        assert_eq!(
            paths,
            [
                "build/dagger.json",
                "build/.dagger",
                "build/scripts/*.py",
                "!build/scripts/local.py",
                "shared/lib"
            ]
        );
        let root = recipe_paths(br#"{"name":"m","source":".dagger"}"#, ".", |_| false).unwrap();
        assert_eq!(root, ["dagger.json", ".dagger"]);
    }

    #[test]
    fn module_code_at_its_root_loads_the_whole_source() {
        let paths = recipe_paths(br#"{"name":"m","source":"."}"#, ".", |_| false).unwrap();
        assert_eq!(paths, ["**"]);
    }

    #[test]
    fn recipe_paths_cannot_leave_the_source() {
        assert!(recipe_paths(br#"{"name":"m","source":"../../etc"}"#, ".", |_| false).is_err());
        assert!(recipe_paths(br#"{"name":"m","include":["../x"]}"#, ".", |_| false).is_err());
    }

    #[test]
    fn default_paths_resolve_like_dagger() {
        assert_eq!(default_location("build", "/").as_deref(), Some("."));
        assert_eq!(default_location("build", "/web").as_deref(), Some("web"));
        assert_eq!(
            default_location("build", "assets").as_deref(),
            Some("build/assets")
        );
        assert_eq!(default_location(".", "..").as_deref(), None);
        assert_eq!(normalized("build-revision"), normalized("buildRevision"));
    }

    #[test]
    fn cache_scope_names_tenant_project_and_branch() {
        let scope = CacheScope {
            tenant_id: "t".into(),
            project_id: "p".into(),
            branch_ref: "refs/heads/main".into(),
        };
        assert_eq!(
            serde_json::to_string(&scope).unwrap(),
            r#"{"tenant_id":"t","project_id":"p","branch_ref":"refs/heads/main"}"#
        );
    }
}

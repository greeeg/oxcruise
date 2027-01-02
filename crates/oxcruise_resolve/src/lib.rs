//! Resolution and classification of dependencies.
//!
//! Wraps one shared [`oxc_resolver::Resolver`] and turns its answer into what
//! oxcruise needs: a graph target plus depcruise-compatible dependency types.

mod classify;
mod manifest;
mod options;
mod overlay;
mod scripts;
mod workspace;

pub use classify::{
    Resolved, Target, bare_package_name, core as classify_core, is_custom_scheme_specifier,
    is_skipped_specifier, tsconfig_paths_match,
};
pub use manifest::{
    InstalledMeta, Manifest, PreloadedInstalled, read_regular_to_string_capped_io,
    scan_dependency_members,
};
pub use options::{ResolveConfig, ResolveMode, TsconfigMode};
pub use overlay::OverlayFs;
pub use oxc_resolver::TsConfig;
pub use scripts::{ScriptUses, extract_script_uses, extract_script_uses_with_own_scripts};
pub use workspace::{
    Workspace, WorkspacePackage, collect_pnpm_included_catalogs, pnpm_include_paths_from_yaml,
    read_contained_catalog_yaml,
};

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use oxc_resolver::{ResolveError, Resolver as OxcResolver, ResolverGeneric, ResolverImpl};
use oxcruise_core::DepKinds;

enum OxcBackend {
    Os(OxcResolver),
    Overlay(ResolverGeneric<overlay::OverlayFsHandle>),
}

impl OxcBackend {
    #[inline]
    fn as_impl(&self) -> &ResolverImpl {
        match self {
            Self::Os(r) => r,
            Self::Overlay(r) => r,
        }
    }

    fn clone_with_options(&self, opts: oxc_resolver::ResolveOptions) -> Self {
        match self {
            Self::Os(r) => Self::Os(r.clone_with_options(opts)),
            Self::Overlay(r) => Self::Overlay(r.clone_with_options(opts)),
        }
    }
}

/// How a dependency extracted from a stylesheet should be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StylesheetResolveMode {
    /// Standard stylesheet reference (`@import`, `@use`, `@forward`).
    #[default]
    Default,
    /// CSS `url(...)` / `@import url(...)`: prefers `.css` before `.scss`/`.sass` and skips partials.
    PreferCss,
    /// `@plugin` / `@config`: resolves with the JS/TS resolver first before stylesheet fallback.
    JsFirst,
}

/// Workspace and manifest cache prepared ahead of [`Resolver`] construction so workspace
/// discovery can overlap with entry directory walking.
pub struct PreloadedWorkspace {
    manifests: manifest::ManifestCache,
    workspace: Workspace,
}

pub struct Resolver {
    esm: OxcBackend,
    cjs: OxcBackend,
    css: OnceLock<OxcBackend>,
    sass: OnceLock<OxcBackend>,
    less: OnceLock<OxcBackend>,
    config: ResolveConfig,
    /// `config.root` without a Windows verbatim prefix, for `relative`.
    plain_root: PathBuf,
    manifests: manifest::ManifestCache,
    workspace: Workspace,
}

impl Resolver {
    pub fn new(config: ResolveConfig) -> Self {
        Self::new_with_pkg_json_dirs(config, None)
    }

    /// Discover workspace packages and seed a [`ManifestCache`] ahead of [`Resolver`]
    /// construction. Pass the result to [`Resolver::new_with_preloaded_workspace`].
    pub fn preload_workspace(
        root: &Path,
        overlay: Option<std::sync::Arc<OverlayFs>>,
        threads: Option<usize>,
    ) -> PreloadedWorkspace {
        let manifests = manifest::ManifestCache::new(overlay);
        let workspace = Workspace::discover_seeded(root, &manifests, threads, None);
        PreloadedWorkspace {
            manifests,
            workspace,
        }
    }

    /// Build a resolver from a [`PreloadedWorkspace`] discovered concurrently with entry walking.
    pub fn new_with_preloaded_workspace(
        config: ResolveConfig,
        preloaded: PreloadedWorkspace,
    ) -> Self {
        Self::with_parts(config, preloaded.manifests, preloaded.workspace)
    }

    /// Build a resolver, optionally reusing pre-walked directories containing `package.json`
    /// from an earlier root walk to avoid a second filesystem traversal for workspace discovery.
    pub fn new_with_pkg_json_dirs(
        config: ResolveConfig,
        pkg_json_dirs: Option<&[PathBuf]>,
    ) -> Self {
        let manifests = manifest::ManifestCache::new(config.overlay.clone());
        let workspace =
            Workspace::discover_seeded(&config.root, &manifests, config.threads, pkg_json_dirs);
        Self::with_parts(config, manifests, workspace)
    }

    /// Build a resolver reusing an already-discovered [`Workspace`] (used when `!overlay.resolve_config_changed`).
    pub fn new_with_workspace(config: ResolveConfig, workspace: Workspace) -> Self {
        let manifests = manifest::ManifestCache::new(config.overlay.clone());
        Self::with_parts(config, manifests, workspace)
    }

    fn with_parts(
        config: ResolveConfig,
        manifests: manifest::ManifestCache,
        workspace: Workspace,
    ) -> Self {
        let esm_opts = options::to_oxc(&config, ResolveMode::Esm);
        let cjs_opts = options::to_oxc(&config, ResolveMode::Cjs);
        // Share the underlying filesystem, package.json, and tsconfig cache between ESM and CJS.
        let (esm, cjs) = match &config.overlay {
            None => {
                let esm = OxcResolver::new(esm_opts);
                let cjs = esm.clone_with_options(cjs_opts);
                (OxcBackend::Os(esm), OxcBackend::Os(cjs))
            }
            Some(ov) => {
                let esm = ResolverGeneric::new_with_file_system(
                    overlay::OverlayFsHandle::new(std::sync::Arc::clone(ov)),
                    esm_opts,
                );
                let cjs = esm.clone_with_options(cjs_opts);
                (OxcBackend::Overlay(esm), OxcBackend::Overlay(cjs))
            }
        };
        Self {
            esm,
            cjs,
            css: OnceLock::new(),
            sass: OnceLock::new(),
            less: OnceLock::new(),
            plain_root: simplify_path(&config.root),
            config,
            manifests,
            workspace,
        }
    }

    pub fn root(&self) -> &Path {
        &self.config.root
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Whether tsconfig discovery/resolution is enabled for this resolver.
    #[inline]
    pub fn uses_tsconfig(&self) -> bool {
        !matches!(self.config.tsconfig, TsconfigMode::None)
    }

    /// Find the `tsconfig.json` governing `from_file`, or `None` when tsconfig resolution is
    /// disabled or no tsconfig applies.
    pub fn find_tsconfig(&self, from_file: &Path) -> Option<std::sync::Arc<TsConfig>> {
        if !self.uses_tsconfig() {
            return None;
        }
        let from_file = &*plain(from_file);
        self.oxc(ResolveMode::Esm)
            .find_tsconfig(from_file)
            .ok()
            .flatten()
    }

    /// Resolve `specifier` as written in `from_file` (an absolute path).
    pub fn resolve(&self, from_file: &Path, specifier: &str, mode: ResolveMode) -> Resolved {
        self.resolve_with_manifest(from_file, specifier, mode, None)
    }

    /// Like [`Resolver::resolve`], reusing an already-fetched `from_manifest` for `from_file`'s
    /// directory (`Some(None)` means no manifest exists above `from_file`).
    pub fn resolve_with_manifest(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: Option<Option<&Manifest>>,
    ) -> Resolved {
        let lookup = match from_manifest {
            Some(m) => classify::ManifestLookup::Known(m),
            None => classify::ManifestLookup::Uncached,
        };
        self.resolve_inner(
            from_file,
            specifier,
            mode,
            lookup,
            None,
            StylesheetResolveMode::Default,
        )
    }

    /// Like [`Resolver::resolve_with_manifest`], lazily populating `from_manifest` only when the
    /// dependency actually resolves to an npm package, and reusing `from_tsconfig` during alias
    /// classification.
    pub fn resolve_with_cached_context(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: &mut Option<Option<std::sync::Arc<Manifest>>>,
        from_tsconfig: Option<Option<&TsConfig>>,
    ) -> Resolved {
        self.resolve_inner(
            from_file,
            specifier,
            mode,
            classify::ManifestLookup::Lazy(from_manifest),
            from_tsconfig,
            StylesheetResolveMode::Default,
        )
    }

    /// Resolve a dependency extracted from a stylesheet (`.css`, `.scss`, `.sass`, `.less`)
    /// using the requested [`StylesheetResolveMode`].
    pub fn resolve_stylesheet_with_cached_context(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: &mut Option<Option<std::sync::Arc<Manifest>>>,
        from_tsconfig: Option<Option<&TsConfig>>,
        style_mode: StylesheetResolveMode,
    ) -> Resolved {
        self.resolve_inner(
            from_file,
            specifier,
            mode,
            classify::ManifestLookup::Lazy(from_manifest),
            from_tsconfig,
            style_mode,
        )
    }

    /// Resolve a stylesheet reference from a non-stylesheet host file (such as an embedded
    /// `<style>` block in `.vue`, `.svelte`, or `.astro`) using an explicit stylesheet extension
    /// (`"css"`, `"scss"`, `"less"`).
    #[expect(clippy::too_many_arguments)]
    pub fn resolve_stylesheet_as(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: &mut Option<Option<std::sync::Arc<Manifest>>>,
        from_tsconfig: Option<Option<&TsConfig>>,
        style_mode: StylesheetResolveMode,
        ext: &str,
    ) -> Resolved {
        if classify::is_skipped_specifier(specifier) {
            return Resolved {
                target: Target::Skip,
                kinds: DepKinds::empty(),
            };
        }
        if specifier.starts_with("node:") {
            return classify::core(specifier);
        }
        let from_file = &*plain(from_file);
        self.resolve_stylesheet(
            from_file,
            specifier,
            mode,
            classify::ManifestLookup::Lazy(from_manifest),
            from_tsconfig,
            style_mode,
            ext,
        )
    }

    fn stylesheet_oxc(&self, kind: options::StylesheetKind) -> &ResolverImpl {
        let cell = match kind {
            options::StylesheetKind::Css => &self.css,
            options::StylesheetKind::Sass => &self.sass,
            options::StylesheetKind::Less => &self.less,
        };
        cell.get_or_init(|| {
            self.esm
                .clone_with_options(options::to_oxc_stylesheet(&self.config, kind))
        })
        .as_impl()
    }

    fn file_exists(&self, path: &Path) -> bool {
        match &self.config.overlay {
            Some(ov) => ov.is_file(path),
            None => path.is_file(),
        }
    }

    /// Canonicalize a directly probed path through the active filesystem so symlinks match
    /// `oxc_resolver`'s default canonicalization.
    fn canonicalize_probed(&self, path: PathBuf) -> PathBuf {
        let res = match &self.config.overlay {
            Some(ov) => ov.canonicalize(&path),
            None => std::fs::canonicalize(&path).map(|c| simplify_path(&c)),
        };
        res.unwrap_or(path)
    }

    fn probe_stylesheet_path(
        &self,
        base_dir: &Path,
        rel: &str,
        kind: options::StylesheetKind,
        allow_sass_partial: bool,
    ) -> Option<PathBuf> {
        let found = self.probe_stylesheet_path_raw(base_dir, rel, kind, allow_sass_partial)?;
        Some(self.canonicalize_probed(found))
    }

    fn probe_stylesheet_path_raw(
        &self,
        base_dir: &Path,
        rel: &str,
        kind: options::StylesheetKind,
        allow_sass_partial: bool,
    ) -> Option<PathBuf> {
        let joined = normalize_joined(base_dir, rel)?;
        let ext = joined.extension().and_then(|e| e.to_str());
        if matches!(ext, Some("css" | "scss" | "sass" | "less")) {
            if self.file_exists(&joined) {
                return Some(joined);
            }
            if allow_sass_partial
                && ext != Some("css")
                && let Some(partial) = with_leading_underscore(&joined)
                && self.file_exists(&partial)
            {
                return Some(partial);
            }
            return None;
        }
        if self.file_exists(&joined) {
            return Some(joined);
        }
        let exts: &[&str] = match kind {
            options::StylesheetKind::Css => &[".css", ".scss", ".sass", ".less"],
            options::StylesheetKind::Sass => &[".scss", ".sass", ".css"],
            options::StylesheetKind::Less => &[".less", ".css"],
        };
        let base_str = joined.to_string_lossy();
        for e in exts {
            let cand = PathBuf::from(format!("{base_str}{e}"));
            if self.file_exists(&cand) {
                return Some(cand);
            }
        }
        if allow_sass_partial && let Some(partial_base) = with_leading_underscore(&joined) {
            let p_str = partial_base.to_string_lossy();
            for e in &[".scss", ".sass", ".css"] {
                let cand = PathBuf::from(format!("{p_str}{e}"));
                if self.file_exists(&cand) {
                    return Some(cand);
                }
            }
        }
        let index_names: &[&str] = if allow_sass_partial {
            &[
                "_index.scss",
                "_index.sass",
                "index.scss",
                "index.sass",
                "index.css",
            ]
        } else {
            match kind {
                options::StylesheetKind::Css => &["index.css"],
                options::StylesheetKind::Sass => &["index.scss", "index.sass", "index.css"],
                options::StylesheetKind::Less => &["index.less", "index.css"],
            }
        };
        for idx in index_names {
            let cand = joined.join(idx);
            if self.file_exists(&cand) {
                return Some(cand);
            }
        }
        None
    }

    #[expect(clippy::too_many_arguments)]
    fn resolve_stylesheet(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: classify::ManifestLookup<'_>,
        from_tsconfig: Option<Option<&TsConfig>>,
        style_mode: StylesheetResolveMode,
        ext: &str,
    ) -> Resolved {
        // `@plugin` / `@config` reference JS/TS plugins or configs first, so a package with both
        // `"style"` and `"main"` resolves its JS entry instead of its stylesheet.
        if style_mode == StylesheetResolveMode::JsFirst {
            match self.oxc(mode).resolve_file(from_file, specifier) {
                Ok(res) => {
                    return classify::resolved(
                        self,
                        from_file,
                        from_manifest,
                        from_tsconfig,
                        specifier,
                        res.into_path_buf(),
                    );
                }
                Err(ResolveError::Builtin { resolved, .. }) => return classify::core(&resolved),
                Err(_) => {}
            }
        }

        let prefer_css = style_mode == StylesheetResolveMode::PreferCss;
        let is_sass = matches!(ext, "scss" | "sass");
        let kind = if prefer_css || ext == "css" {
            options::StylesheetKind::Css
        } else if is_sass {
            options::StylesheetKind::Sass
        } else {
            options::StylesheetKind::Less
        };
        let allow_sass_partial = is_sass && !prefer_css && !specifier.ends_with(".css");
        let from_dir = from_file.parent().unwrap_or(from_file);
        let has_explicit_alias = self
            .config
            .alias
            .iter()
            .any(|(k, _)| classify::alias_matches(k, specifier));
        let has_config_alias = has_explicit_alias
            || classify::has_explicit_alias_or_tsconfig_path(
                self,
                from_file,
                from_tsconfig,
                specifier,
            );

        // Vite-style root-relative `/src/...` stylesheet imports resolve from the nearest
        // package/app root (falling back to the cruise root).
        if !has_config_alias
            && let Some(root_rel) = specifier.strip_prefix('/')
            && let Some(found) =
                self.probe_root_relative_stylesheet(from_dir, root_rel, kind, allow_sass_partial)
        {
            return classify::resolved(
                self,
                from_file,
                from_manifest,
                from_tsconfig,
                specifier,
                found,
            );
        }

        let is_relative_or_sass_sibling = specifier.starts_with("./")
            || specifier.starts_with("../")
            || (allow_sass_partial
                && !specifier.starts_with(['/', '@', '#'])
                && !specifier.contains(':'));

        // Relative paths (and bare Sass `@use "tokens"` relative to the current directory).
        if !has_config_alias
            && is_relative_or_sass_sibling
            && let Some(found) =
                self.probe_stylesheet_path(from_dir, specifier, kind, allow_sass_partial)
        {
            return classify::resolved(
                self,
                from_file,
                from_manifest,
                from_tsconfig,
                specifier,
                found,
            );
        }

        // Primary stylesheet resolver (aliases, tsconfig paths, node_modules `style`/`sass` exports).
        let primary = self.stylesheet_oxc(kind);
        let mut resolved_path = primary
            .resolve_file(from_file, specifier)
            .ok()
            .map(oxc_resolver::Resolution::into_path_buf);

        // For `@import url(...)` in Sass where `.css` didn't exist, fall back to Sass extensions.
        if resolved_path.is_none() && prefer_css && is_sass {
            resolved_path = self
                .stylesheet_oxc(options::StylesheetKind::Sass)
                .resolve_file(from_file, specifier)
                .ok()
                .map(oxc_resolver::Resolution::into_path_buf);
        }

        // Aliased / package Sass partials (`@/styles/tokens` -> `@/styles/_tokens`, `/_index`).
        if resolved_path.is_none() && allow_sass_partial {
            let sass = self.stylesheet_oxc(options::StylesheetKind::Sass);
            if let Some(partial_spec) = sass_partial_specifier(specifier)
                && let Ok(res) = sass.resolve_file(from_file, &partial_spec)
            {
                resolved_path = Some(res.into_path_buf());
            } else if !specifier.ends_with('/') {
                let index_spec = format!("{specifier}/_index");
                if let Ok(res) = sass.resolve_file(from_file, &index_spec) {
                    resolved_path = Some(res.into_path_buf());
                }
            }
        }

        // Fallback to JS/TS resolver for `@plugin` / `@config` (e.g. `@tailwindcss/typography`,
        // `./tailwind.config.ts`).
        let path = match resolved_path {
            Some(path) => path,
            None => match self.oxc(mode).resolve_file(from_file, specifier) {
                Ok(res) => res.into_path_buf(),
                Err(ResolveError::Builtin { resolved, .. }) => return classify::core(&resolved),
                Err(_)
                    if classify::is_custom_scheme_specifier(specifier)
                        && !classify::has_explicit_alias_or_tsconfig_path(
                            self,
                            from_file,
                            from_tsconfig,
                            specifier,
                        ) =>
                {
                    return Resolved {
                        target: Target::Skip,
                        kinds: DepKinds::empty(),
                    };
                }
                Err(e) => {
                    // When a catch-all or unmatched `tsconfig.paths` pattern (e.g. `"*": ["types/*"]`)
                    // matched `specifier` without resolving any target, retain package-root and
                    // relative stylesheet probing rather than failing resolution.
                    if has_config_alias && !has_explicit_alias {
                        if let Some(root_rel) = specifier.strip_prefix('/')
                            && let Some(found) = self.probe_root_relative_stylesheet(
                                from_dir,
                                root_rel,
                                kind,
                                allow_sass_partial,
                            )
                        {
                            return classify::resolved_without_alias(
                                self,
                                from_file,
                                from_manifest,
                                specifier,
                                found,
                            );
                        }
                        if is_relative_or_sass_sibling
                            && let Some(found) = self.probe_stylesheet_path(
                                from_dir,
                                specifier,
                                kind,
                                allow_sass_partial,
                            )
                        {
                            return classify::resolved_without_alias(
                                self,
                                from_file,
                                from_manifest,
                                specifier,
                                found,
                            );
                        }
                    }
                    return classify::unresolved(&e);
                }
            },
        };

        // When only a `tsconfig.paths` catch-all matched and fell through to `node_modules`
        // without resolving a local alias target, keep the sibling Sass partial ahead of the
        // installed package (matching pre-tsconfig resolution order).
        if has_config_alias
            && !has_explicit_alias
            && is_relative_or_sass_sibling
            && classify::npm_package_and_dir(&path).is_some()
            && let Some(found) =
                self.probe_stylesheet_path(from_dir, specifier, kind, allow_sass_partial)
        {
            return classify::resolved_without_alias(
                self,
                from_file,
                from_manifest,
                specifier,
                found,
            );
        }

        classify::resolved(
            self,
            from_file,
            from_manifest,
            from_tsconfig,
            specifier,
            path,
        )
    }

    fn probe_root_relative_stylesheet(
        &self,
        from_dir: &Path,
        root_rel: &str,
        kind: options::StylesheetKind,
        allow_sass_partial: bool,
    ) -> Option<PathBuf> {
        let mut roots: Vec<PathBuf> = vec![];
        if let Some(m) = self.manifests.nearest(from_dir) {
            roots.push(m.dir.clone());
        }
        if !roots.iter().any(|r| r == &self.plain_root) {
            roots.push(self.plain_root.clone());
        }
        for root_dir in roots {
            if let Some(found) =
                self.probe_stylesheet_path(&root_dir, root_rel, kind, allow_sass_partial)
            {
                return Some(found);
            }
        }
        None
    }

    fn resolve_inner(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: classify::ManifestLookup<'_>,
        from_tsconfig: Option<Option<&TsConfig>>,
        style_mode: StylesheetResolveMode,
    ) -> Resolved {
        if classify::is_skipped_specifier(specifier) {
            return Resolved {
                target: Target::Skip,
                kinds: DepKinds::empty(),
            };
        }
        if specifier.starts_with("node:") {
            return classify::core(specifier);
        }
        // oxc_resolver's tsconfig discovery does not recognise `\\?\` paths.
        let from_file = &*plain(from_file);
        if let Some(ext) = from_file.extension().and_then(|e| e.to_str())
            && matches!(ext, "css" | "scss" | "sass" | "less")
        {
            return self.resolve_stylesheet(
                from_file,
                specifier,
                mode,
                from_manifest,
                from_tsconfig,
                style_mode,
                ext,
            );
        }
        let spec_style_kind = stylesheet_kind_for_specifier(specifier);
        match self.oxc(mode).resolve_file(from_file, specifier) {
            Ok(res) => {
                let path = res.into_path_buf();
                // If a JS/TS/SFC file imports a stylesheet subpath (e.g. `pkg/styles.css`) and a
                // package's `exports` lists `"types"` first without `"import"`/`"default"`, fall
                // back to the stylesheet resolver (`style` export condition) so we resolve the CSS
                // asset instead of a `.d.ts` file.
                if let Some(kind) = spec_style_kind
                    && is_dts_path(&path)
                    && let Ok(style_res) =
                        self.stylesheet_oxc(kind).resolve_file(from_file, specifier)
                {
                    return classify::resolved(
                        self,
                        from_file,
                        from_manifest,
                        from_tsconfig,
                        specifier,
                        style_res.into_path_buf(),
                    );
                }
                classify::resolved(
                    self,
                    from_file,
                    from_manifest,
                    from_tsconfig,
                    specifier,
                    path,
                )
            }
            Err(ResolveError::Builtin { resolved, .. }) => classify::core(&resolved),
            Err(e) => {
                if let Some(kind) = spec_style_kind
                    && let Ok(style_res) =
                        self.stylesheet_oxc(kind).resolve_file(from_file, specifier)
                {
                    return classify::resolved(
                        self,
                        from_file,
                        from_manifest,
                        from_tsconfig,
                        specifier,
                        style_res.into_path_buf(),
                    );
                }
                // Fallback for relative filenames containing a literal `?` (e.g. `./what?v.ts`)
                // which `oxc_resolver` strips as a query string before probing disk.
                if (specifier.starts_with("./") || specifier.starts_with("../"))
                    && specifier.contains('?')
                    && let Some(found) = self.probe_literal_question_mark(from_file, specifier)
                {
                    return classify::resolved(
                        self,
                        from_file,
                        from_manifest,
                        from_tsconfig,
                        specifier,
                        found,
                    );
                }
                // Leading-slash aliases (`/@/util` in `resolve.alias` or `tsconfig.paths`) are
                // treated as filesystem-absolute paths by `oxc_resolver`, so rewrite them here
                // before falling back to `public/`/`static/` assets.
                if specifier.starts_with('/') {
                    if let Some(found) =
                        self.resolve_leading_slash_alias(from_file, specifier, mode, from_tsconfig)
                    {
                        return classify::resolved(
                            self,
                            from_file,
                            from_manifest,
                            from_tsconfig,
                            specifier,
                            found,
                        );
                    }
                    // Vite/Astro `public/` and SvelteKit `static/` root-relative asset imports
                    // (e.g. `import icon from "/icon.svg?url"`). Script files without an asset query
                    // stay unresolved so missing code imports are still reported.
                    if let Some(found) = self.probe_public_asset(from_file, specifier) {
                        return classify::resolved(
                            self,
                            from_file,
                            from_manifest,
                            from_tsconfig,
                            specifier,
                            found,
                        );
                    }
                }
                if specifier == "pnpapi" {
                    return classify::core("pnpapi");
                }
                if classify::is_custom_scheme_specifier(specifier)
                    && !classify::has_explicit_alias_or_tsconfig_path(
                        self,
                        from_file,
                        from_tsconfig,
                        specifier,
                    )
                {
                    return Resolved {
                        target: Target::Skip,
                        kinds: DepKinds::empty(),
                    };
                }
                classify::unresolved(&e)
            }
        }
    }

    fn resolve_leading_slash_alias(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_tsconfig: Option<Option<&TsConfig>>,
    ) -> Option<PathBuf> {
        let oxc = self.oxc(mode);
        for (key, targets) in &self.config.alias {
            if !classify::alias_matches(key, specifier) {
                continue;
            }
            let exact = key.strip_suffix('$');
            let rest = match exact {
                Some(_) => "",
                None => specifier.strip_prefix(key.as_str()).unwrap_or(""),
            };
            for target in targets {
                let rewritten = if rest.is_empty() {
                    target.clone()
                } else {
                    format!("{}{}", target.trim_end_matches('/'), rest)
                };
                if let Ok(res) = oxc.resolve_file(from_file, &rewritten) {
                    return Some(res.into_path_buf());
                }
            }
        }
        if !matches!(self.config.tsconfig, options::TsconfigMode::None) {
            let owned_ts;
            let ts = match from_tsconfig {
                Some(ts) => ts,
                None => {
                    owned_ts = self
                        .oxc(ResolveMode::Esm)
                        .find_tsconfig(from_file)
                        .ok()
                        .flatten();
                    owned_ts.as_deref()
                }
            };
            if let Some(ts) = ts
                && let Some(paths) = &ts.compiler_options.paths
            {
                let base_dir = ts
                    .compiler_options
                    .base_url
                    .as_deref()
                    .or_else(|| ts.path.parent());
                if let Some(base_dir) = base_dir {
                    let mut exact_match: Option<&[PathBuf]> = None;
                    let mut best_wild: Option<(usize, usize, &str, &str, &[PathBuf])> = None;
                    for (pattern, targets) in paths.iter() {
                        if !pattern.starts_with('/') {
                            continue;
                        }
                        match pattern.split_once('*') {
                            None => {
                                if pattern == specifier {
                                    exact_match = Some(targets.as_slice());
                                    break;
                                }
                            }
                            Some((pre, post)) => {
                                if specifier.len() >= pre.len() + post.len()
                                    && specifier.starts_with(pre)
                                    && specifier.ends_with(post)
                                {
                                    let mid = &specifier[pre.len()..specifier.len() - post.len()];
                                    let key = (pre.len(), post.len(), pattern.as_str());
                                    if best_wild
                                        .is_none_or(|(bp, bs, bpat, _, _)| key > (bp, bs, bpat))
                                    {
                                        best_wild = Some((
                                            pre.len(),
                                            post.len(),
                                            pattern.as_str(),
                                            mid,
                                            targets.as_slice(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    let selected = exact_match
                        .map(|targets| ("", targets))
                        .or_else(|| best_wild.map(|(_, _, _, mid, targets)| (mid, targets)));
                    if let Some((mid, targets)) = selected {
                        for target in targets {
                            let Some(target_str) = target.to_str() else {
                                continue;
                            };
                            let expanded = match target_str.split_once('*') {
                                Some((pre, post)) => format!("{pre}{mid}{post}"),
                                None => target_str.to_string(),
                            };
                            let abs = if Path::new(&expanded).is_absolute() {
                                PathBuf::from(&expanded)
                            } else {
                                base_dir.join(&expanded)
                            };
                            if let Some(s) = abs.to_str()
                                && let Ok(res) = oxc.resolve_file(from_file, s)
                            {
                                return Some(res.into_path_buf());
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn probe_public_asset(&self, from_file: &Path, specifier: &str) -> Option<PathBuf> {
        let stripped = specifier.strip_prefix('/')?;
        let (path_part, query) = match stripped.find(['?', '#']) {
            Some(idx) => (&stripped[..idx], Some(&stripped[idx..])),
            None => (stripped, None),
        };
        if path_part.is_empty() {
            return None;
        }
        // Reject raw script imports from `public/`/`static/` unless explicitly queried as an asset.
        let ext = path_part.rsplit_once('.').map(|(_, e)| e);
        let is_script_ext = matches!(
            ext,
            Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts")
        );
        let has_asset_query = query.is_some_and(|q| {
            let q = q.trim_start_matches('?');
            q.split('&').any(|p| {
                matches!(
                    p.split_once('=').map_or(p, |(k, _)| k),
                    "url" | "raw" | "inline" | "worker"
                )
            })
        });
        if is_script_ext && !has_asset_query {
            return None;
        }
        let from_dir = from_file.parent().unwrap_or(from_file);
        let mut roots: Vec<PathBuf> = vec![];
        if let Some(m) = self.manifests.nearest(from_dir) {
            roots.push(m.dir.clone());
        }
        if !roots.iter().any(|r| r == &self.plain_root) {
            roots.push(self.plain_root.clone());
        }
        for root_dir in roots {
            for dir_name in ["public", "static"] {
                let base = root_dir.join(dir_name);
                if let Some(cand) = normalize_joined(&base, path_part)
                    && cand.starts_with(&base)
                    && self.file_exists(&cand)
                {
                    return Some(self.canonicalize_probed(cand));
                }
            }
        }
        None
    }

    fn probe_literal_question_mark(&self, from_file: &Path, specifier: &str) -> Option<PathBuf> {
        let from_dir = from_file.parent()?;
        let joined = normalize_joined(from_dir, specifier)?;
        if self.file_exists(&joined) {
            return Some(self.canonicalize_probed(joined));
        }
        let base_str = joined.to_string_lossy();
        for ext in options::DEFAULT_EXTENSIONS {
            let cand = PathBuf::from(format!("{base_str}{ext}"));
            if self.file_exists(&cand) {
                return Some(self.canonicalize_probed(cand));
            }
        }
        None
    }

    pub(crate) fn oxc(&self, mode: ResolveMode) -> &ResolverImpl {
        match mode {
            ResolveMode::Esm => self.esm.as_impl(),
            ResolveMode::Cjs => self.cjs.as_impl(),
        }
    }
    pub(crate) fn config(&self) -> &ResolveConfig {
        &self.config
    }

    /// The `package.json` that governs files in `dir`: the nearest one in `dir` or above.
    /// The same lookup that classifies `npm-*` dependencies, so the two always agree.
    pub fn nearest_manifest(&self, dir: &Path) -> Option<std::sync::Arc<Manifest>> {
        self.manifests.nearest(dir)
    }

    /// Build a [`oxcruise_core::DeclaredManifest`] using this resolver's workspace and
    /// installed-package cache, optionally returning the parsed `package.json` JSON value when
    /// `need_doc` is true.
    pub fn declared_manifest(
        &self,
        manifest: &Manifest,
        root: &Path,
        peers: bool,
        need_doc: bool,
    ) -> (oxcruise_core::DeclaredManifest, Option<serde_json::Value>) {
        manifest.declared_inner(
            root,
            peers,
            need_doc,
            Some(&self.workspace),
            Some(&self.manifests),
            None,
        )
    }

    /// Like [`Resolver::declared_manifest`], using lock-free pre-resolved installed-package
    /// metadata.
    pub fn declared_manifest_with_preloaded(
        &self,
        manifest: &Manifest,
        root: &Path,
        peers: bool,
        need_doc: bool,
        preloaded: Option<&PreloadedInstalled>,
    ) -> (oxcruise_core::DeclaredManifest, Option<serde_json::Value>) {
        manifest.declared_inner(
            root,
            peers,
            need_doc,
            Some(&self.workspace),
            Some(&self.manifests),
            preloaded,
        )
    }

    /// Path relative to the cruise root, with `/` separators. Paths outside the
    /// root keep their `..` segments.
    pub fn relative(&self, path: &Path) -> String {
        relative_plain(&self.plain_root, path)
    }
}

fn normalize_joined(base: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = base.to_path_buf();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !out.pop() {
                    return None;
                }
            }
            s => out.push(s),
        }
    }
    Some(out)
}

fn with_leading_underscore(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    if name.starts_with('_') {
        return None;
    }
    Some(path.with_file_name(format!("_{name}")))
}

fn sass_partial_specifier(spec: &str) -> Option<String> {
    if spec.is_empty() || spec.ends_with('/') {
        return None;
    }
    match spec.rsplit_once('/') {
        Some((dir, base)) => {
            if base.is_empty() || base.starts_with('_') {
                None
            } else {
                Some(format!("{dir}/_{base}"))
            }
        }
        None => (!spec.starts_with('_')).then(|| format!("_{spec}")),
    }
}

/// Drops the Windows verbatim prefix (`\\?\C:\x` -> `C:\x`, `\\?\UNC\h\s` -> `\\h\s`).
///
/// `Path::canonicalize` returns verbatim paths on Windows while the resolver and most
/// tools return plain ones, and `strip_prefix` treats the two spellings as unrelated.
/// Other verbatim forms (`\\?\Volume{..}`) and non-Windows paths are returned as is.
pub fn simplify_path(path: &Path) -> PathBuf {
    strip_verbatim(path).into_owned()
}

fn strip_verbatim(path: &Path) -> Cow<'_, Path> {
    let Some(s) = path.to_str() else {
        return Cow::Borrowed(path);
    };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return Cow::Owned(PathBuf::from(format!(r"\\{rest}")));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => Cow::Owned(PathBuf::from(rest)),
        _ => Cow::Borrowed(path),
    }
}

/// [`simplify_path`] without copying the paths that need no change.
#[cfg(windows)]
pub(crate) fn plain(path: &Path) -> Cow<'_, Path> {
    strip_verbatim(path)
}

/// On Unix, OS paths never carry a Windows verbatim prefix.
#[cfg(not(windows))]
#[inline]
pub(crate) fn plain(path: &Path) -> Cow<'_, Path> {
    Cow::Borrowed(path)
}

pub fn relative_to(root: &Path, path: &Path) -> String {
    relative_plain(&plain(root), path)
}

/// [`relative_to`] for a `root` that is already plain.
fn relative_plain(root: &Path, path: &Path) -> String {
    #[cfg(unix)]
    {
        let root_bytes = root.as_os_str().as_encoded_bytes();
        let path_bytes = path.as_os_str().as_encoded_bytes();
        let root_trimmed = if root_bytes.len() > 1 {
            root_bytes.strip_suffix(b"/").unwrap_or(root_bytes)
        } else {
            root_bytes
        };
        if let Some(rest) = path_bytes.strip_prefix(root_trimmed) {
            let rel_bytes = if root_trimmed == b"/" || rest.is_empty() {
                Some(rest)
            } else {
                rest.strip_prefix(b"/")
            };
            if let Some(rel_bytes) = rel_bytes
                && !rel_bytes.starts_with(b"/")
                && rel_bytes != b"."
                && !rel_bytes.starts_with(b"./")
                && let Ok(s) = std::str::from_utf8(rel_bytes)
            {
                return s.to_owned();
            }
        }
    }
    let path = plain(path);
    let rel = match path.strip_prefix(root) {
        Ok(r) => Cow::Borrowed(r),
        Err(_) => Cow::Owned(diff_paths(&path, root).unwrap_or_else(|| path.to_path_buf())),
    };
    let s = rel.to_string_lossy();
    #[cfg(windows)]
    if s.contains('\\') {
        return s.replace('\\', "/");
    }
    s.into_owned()
}

fn diff_paths(path: &Path, base: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let (mut a, mut b) = (path.components(), base.components());
    let mut out: Vec<Component> = vec![];
    loop {
        match (a.next(), b.next()) {
            (None, None) => break,
            (Some(x), None) => {
                out.push(x);
                out.extend(a);
                break;
            }
            (None, Some(_)) => out.push(Component::ParentDir),
            (Some(x), Some(y)) if out.is_empty() && x == y => {}
            (Some(x), Some(_)) => {
                out.push(Component::ParentDir);
                for _ in b {
                    out.push(Component::ParentDir);
                }
                out.push(x);
                out.extend(a);
                break;
            }
        }
    }
    Some(out.iter().map(|c| c.as_os_str()).collect())
}

fn stylesheet_kind_for_specifier(specifier: &str) -> Option<options::StylesheetKind> {
    let path = specifier.split(['?', '#']).next().unwrap_or(specifier);
    let (_, ext) = path.rsplit_once('.')?;
    if ext.eq_ignore_ascii_case("css") {
        Some(options::StylesheetKind::Css)
    } else if ext.eq_ignore_ascii_case("scss") || ext.eq_ignore_ascii_case("sass") {
        Some(options::StylesheetKind::Sass)
    } else if ext.eq_ignore_ascii_case("less") {
        Some(options::StylesheetKind::Less)
    } else {
        None
    }
}

fn is_dts_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".d.ts") || n.ends_with(".d.mts") || n.ends_with(".d.cts"))
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn simplify_path_drops_only_drive_and_unc_verbatim_prefixes() {
        let p = |s: &str| simplify_path(Path::new(s));
        assert_eq!(p(r"\\?\D:\a\b"), PathBuf::from(r"D:\a\b"));
        assert_eq!(p(r"\\?\UNC\host\share\x"), PathBuf::from(r"\\host\share\x"));
        assert_eq!(p(r"\\?\Volume{1}\x"), PathBuf::from(r"\\?\Volume{1}\x"));
        assert_eq!(p("/a/b"), PathBuf::from("/a/b"));
    }

    #[cfg(windows)]
    #[test]
    fn relative_to_treats_verbatim_and_plain_spellings_alike() {
        assert_eq!(
            relative_to(Path::new(r"\\?\D:\a"), Path::new(r"D:\a\src\x.ts")),
            "src/x.ts"
        );
    }

    #[cfg(unix)]
    #[test]
    fn relative_plain_unix_fast_path_handles_edge_cases() {
        let rel = |r: &str, p: &str| relative_plain(Path::new(r), Path::new(p));
        // Inside root
        assert_eq!(rel("/repo", "/repo/src/a.ts"), "src/a.ts");
        assert_eq!(rel("/repo/", "/repo/src/a.ts"), "src/a.ts");
        assert_eq!(rel("/", "/src/a.ts"), "src/a.ts");
        // Equal to root
        assert_eq!(rel("/repo", "/repo"), "");
        assert_eq!(rel("/repo/", "/repo"), "");
        // Sibling prefix must NOT be falsely stripped
        assert_eq!(rel("/repo", "/repo2/src/a.ts"), "../repo2/src/a.ts");
        // Outside root
        assert_eq!(rel("/repo/sub", "/other/a.ts"), "../../other/a.ts");
        // Redundant slashes / curdir fall back cleanly
        assert_eq!(rel("/repo", "/repo/./src/a.ts"), "src/a.ts");
        assert_eq!(rel("/repo", "/repo//src/a.ts"), "src/a.ts");
    }

    #[test]
    fn stylesheet_resolution_handles_sass_partials_url_preference_and_root_relative() {
        let dir = tempfile::tempdir().unwrap();
        let root = simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let write = |rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        write("package.json", r#"{ "name": "app" }"#);
        write("src/styles/app.scss", "");
        write("src/styles/_tokens.scss", "");
        write("src/styles/mixins/_index.scss", "");
        write("src/styles/reset.css", "");
        write("src/styles/reset.scss", "");
        write("src/styles/_only-partial.scss", "");
        write("src/base/theme.scss", "");
        write("src/styles/other.less", "");
        write("src/styles/vars.less", "");

        let resolver = Resolver::new(ResolveConfig::new(&root));
        let app_scss = root.join("src/styles/app.scss");
        let other_less = root.join("src/styles/other.less");

        // Sass partial (`./tokens` -> `_tokens.scss`) and directory `_index.scss`
        assert_eq!(
            resolver
                .resolve(&app_scss, "./tokens", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/styles/_tokens.scss"))
        );
        assert_eq!(
            resolver
                .resolve(&app_scss, "./mixins", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/styles/mixins/_index.scss"))
        );
        // Explicit `.css` in Sass must NOT probe `_only-partial.scss` (Knip #2650)
        assert!(matches!(
            resolver
                .resolve(&app_scss, "./only-partial.css", ResolveMode::Esm)
                .target,
            Target::Unresolved(_)
        ));
        // `@import url("./reset")` (`StylesheetResolveMode::PreferCss`) prefers `.css` over `.scss` (Fallow #7323)
        let mut manifest_slot = None;
        assert_eq!(
            resolver
                .resolve_stylesheet_with_cached_context(
                    &app_scss,
                    "./reset",
                    ResolveMode::Esm,
                    &mut manifest_slot,
                    None,
                    StylesheetResolveMode::PreferCss,
                )
                .target,
            Target::Local(root.join("src/styles/reset.css"))
        );
        // Plain Sass `@use "./reset"` prefers `.scss` over `.css`
        assert_eq!(
            resolver
                .resolve(&app_scss, "./reset", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/styles/reset.scss"))
        );
        // Vite-style root-relative `/src/base/theme`
        assert_eq!(
            resolver
                .resolve(&app_scss, "/src/base/theme", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/base/theme.scss"))
        );
        // Less extensionless import
        assert_eq!(
            resolver
                .resolve(&other_less, "./vars", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/styles/vars.less"))
        );
    }

    #[test]
    fn custom_scheme_specifiers_skip_unless_aliased() {
        let dir = tempfile::tempdir().unwrap();
        let root = simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.ts"), "").unwrap();
        std::fs::write(root.join("src/virtual-mod.ts"), "").unwrap();

        let mut cfg = ResolveConfig::new(&root);
        cfg.alias.push((
            "virtual:aliased".to_string(),
            vec![
                root.join("src/virtual-mod.ts")
                    .to_string_lossy()
                    .into_owned(),
            ],
        ));
        let resolver = Resolver::new(cfg);
        let app = root.join("src/app.ts");

        // Unaliased virtual schemes skip cleanly.
        for spec in [
            "virtual:pwa-register",
            "uno:icons.css",
            "cloudflare:workers",
            "bun:sqlite",
            "astro:content",
            "directcss:./x",
        ] {
            assert_eq!(
                resolver.resolve(&app, spec, ResolveMode::Esm).target,
                Target::Skip,
                "expected {spec} to skip"
            );
        }
        // Configured alias for a custom scheme still resolves.
        assert_eq!(
            resolver
                .resolve(&app, "virtual:aliased", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/virtual-mod.ts"))
        );
        // Broken configured alias for a custom scheme stays Unresolved instead of silently Skip.
        let mut broken_cfg = ResolveConfig::new(&root);
        broken_cfg.alias.push((
            "virtual:broken".to_string(),
            vec![
                root.join("src/does-not-exist.ts")
                    .to_string_lossy()
                    .into_owned(),
            ],
        ));
        let broken_resolver = Resolver::new(broken_cfg);
        assert!(matches!(
            broken_resolver
                .resolve(&app, "virtual:broken", ResolveMode::Esm)
                .target,
            Target::Unresolved(_)
        ));
        // `node:` stays Core; Windows drive prefixes are not treated as custom schemes.
        assert_eq!(
            resolver.resolve(&app, "node:fs", ResolveMode::Esm).target,
            Target::Core("fs".to_string())
        );
        assert!(!is_custom_scheme_specifier("C:\\foo\\bar.ts"));
        assert!(!is_custom_scheme_specifier("file:///tmp/a.ts"));
        assert!(!is_custom_scheme_specifier("node:path"));
    }

    #[cfg(unix)]
    #[test]
    fn literal_question_mark_in_relative_filename_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let root = simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/index.ts"), "").unwrap();
        std::fs::write(root.join("src/what?v.ts"), "").unwrap();

        let resolver = Resolver::new(ResolveConfig::new(&root));
        let index = root.join("src/index.ts");
        assert_eq!(
            resolver
                .resolve(&index, "./what?v.ts", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/what?v.ts"))
        );
        assert_eq!(
            resolver
                .resolve(&index, "./what?v", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/what?v.ts"))
        );
    }

    #[test]
    fn stylesheet_plugin_resolves_js_entry_before_style_field() {
        let dir = tempfile::tempdir().unwrap();
        let root = simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        write("src/app.css", "");
        write(
            "node_modules/dual-plugin/package.json",
            r#"{"name":"dual-plugin","main":"./plugin.js","style":"./styles.css"}"#,
        );
        write("node_modules/dual-plugin/plugin.js", "module.exports = {};");
        write("node_modules/dual-plugin/styles.css", "body {}");

        let resolver = Resolver::new(ResolveConfig::new(&root));
        let app_css = root.join("src/app.css");
        let mut manifest_slot = None;

        // `@plugin "dual-plugin"` (`JsFirst`) resolves `./plugin.js`.
        assert_eq!(
            resolver
                .resolve_stylesheet_with_cached_context(
                    &app_css,
                    "dual-plugin",
                    ResolveMode::Esm,
                    &mut manifest_slot,
                    None,
                    StylesheetResolveMode::JsFirst,
                )
                .target,
            Target::Npm {
                path: root.join("node_modules/dual-plugin/plugin.js"),
                package: "dual-plugin".to_string(),
            }
        );
        // Normal `@import "dual-plugin"` (`Default`) still resolves `./styles.css`.
        assert_eq!(
            resolver
                .resolve_stylesheet_with_cached_context(
                    &app_css,
                    "dual-plugin",
                    ResolveMode::Esm,
                    &mut manifest_slot,
                    None,
                    StylesheetResolveMode::Default,
                )
                .target,
            Target::Npm {
                path: root.join("node_modules/dual-plugin/styles.css"),
                package: "dual-plugin".to_string(),
            }
        );
    }

    #[test]
    fn exact_dollar_alias_does_not_block_root_relative_stylesheet_probe() {
        let dir = tempfile::tempdir().unwrap();
        let root = simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.scss"), "").unwrap();
        std::fs::write(root.join("src/theme.scss"), "$c: red;").unwrap();

        let mut cfg = ResolveConfig::new(&root);
        cfg.alias
            .push(("/src$".to_string(), vec!["./src/index.ts".to_string()]));
        let resolver = Resolver::new(cfg);
        let app_scss = root.join("src/app.scss");
        let mut manifest_slot = None;

        // `/src$` is an exact alias, so `/src/theme.scss` must still resolve via root-relative probe.
        assert_eq!(
            resolver
                .resolve_stylesheet_with_cached_context(
                    &app_scss,
                    "/src/theme.scss",
                    ResolveMode::Esm,
                    &mut manifest_slot,
                    None,
                    StylesheetResolveMode::Default,
                )
                .target,
            Target::Local(root.join("src/theme.scss"))
        );
    }

    #[test]
    fn js_import_of_css_subpath_uses_style_export_condition() {
        let dir = tempfile::tempdir().unwrap();
        let root = simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.ts"), "import 'ui-kit/styles.css';\n").unwrap();
        let pkg_dir = root.join("node_modules/ui-kit");
        std::fs::create_dir_all(pkg_dir.join("dist")).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{
                "name": "ui-kit",
                "exports": {
                    "./styles.css": {
                        "types": "./dist/styles.d.ts",
                        "style": "./dist/styles.css"
                    },
                    "./theme.scss": {
                        "sass": "./dist/theme.scss"
                    }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(pkg_dir.join("dist/styles.d.ts"), "export {};\n").unwrap();
        std::fs::write(pkg_dir.join("dist/styles.css"), "body {}\n").unwrap();
        std::fs::write(pkg_dir.join("dist/theme.scss"), "$c: red;\n").unwrap();

        let resolver = Resolver::new(ResolveConfig::new(&root));
        let app_ts = root.join("src/app.ts");

        let css_res = resolver.resolve(&app_ts, "ui-kit/styles.css", ResolveMode::Esm);
        assert_eq!(
            css_res.target,
            Target::Npm {
                path: pkg_dir.join("dist/styles.css"),
                package: "ui-kit".into(),
            }
        );

        let scss_res = resolver.resolve(&app_ts, "ui-kit/theme.scss", ResolveMode::Esm);
        assert_eq!(
            scss_res.target,
            Target::Npm {
                path: pkg_dir.join("dist/theme.scss"),
                package: "ui-kit".into(),
            }
        );
    }

    #[test]
    fn catch_all_tsconfig_paths_keeps_stylesheet_root_probe_and_leading_slash_uses_longest_prefix()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src/special")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "*": ["types/*"],
                        "/@/special/*": ["missing/*"],
                        "/@/*": ["src/*"]
                    }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(root.join("src/app.css"), "").unwrap();
        std::fs::write(root.join("src/theme.css"), "body {}").unwrap();
        std::fs::write(root.join("src/app.scss"), "").unwrap();
        std::fs::write(root.join("src/_tokens.scss"), "$c: red;").unwrap();
        std::fs::create_dir_all(root.join("node_modules/tokens")).unwrap();
        std::fs::write(
            root.join("node_modules/tokens/package.json"),
            r#"{"name":"tokens","style":"./index.css"}"#,
        )
        .unwrap();
        std::fs::write(root.join("node_modules/tokens/index.css"), "body {}").unwrap();
        std::fs::create_dir_all(root.join("node_modules/bootstrap/dist/css")).unwrap();
        std::fs::write(
            root.join("node_modules/bootstrap/package.json"),
            r#"{"name":"bootstrap"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules/bootstrap/dist/css/bootstrap.css"),
            "body {}",
        )
        .unwrap();
        std::fs::write(root.join("src/app.ts"), "").unwrap();
        std::fs::write(root.join("src/util.ts"), "export const u = 1;\n").unwrap();
        std::fs::write(root.join("src/special/util.ts"), "export const s = 2;\n").unwrap();

        let resolver = Resolver::new(ResolveConfig::new(&root));
        let app_css = root.join("src/app.css");
        let app_scss = root.join("src/app.scss");
        let mut manifest_slot = None;

        // Catch-all `"*": ["types/*"]` does not resolve `/src/theme.css`, so package-root
        // stylesheet probing must still resolve `src/theme.css`.
        assert_eq!(
            resolver
                .resolve_stylesheet_with_cached_context(
                    &app_css,
                    "/src/theme.css",
                    ResolveMode::Esm,
                    &mut manifest_slot,
                    None,
                    StylesheetResolveMode::Default,
                )
                .target,
            Target::Local(root.join("src/theme.css"))
        );

        // Root-relative retry into `node_modules` must preserve `Target::Npm` classification.
        assert_eq!(
            resolver
                .resolve_stylesheet_with_cached_context(
                    &app_css,
                    "/node_modules/bootstrap/dist/css/bootstrap.css",
                    ResolveMode::Esm,
                    &mut manifest_slot,
                    None,
                    StylesheetResolveMode::Default,
                )
                .target,
            Target::Npm {
                path: root.join("node_modules/bootstrap/dist/css/bootstrap.css"),
                package: "bootstrap".to_string(),
            }
        );

        // Catch-all `"*": ["types/*"]` must not let an installed `tokens` package shadow the
        // sibling `_tokens.scss` partial on `@use "tokens"`.
        let sass_res = resolver.resolve_stylesheet_with_cached_context(
            &app_scss,
            "tokens",
            ResolveMode::Esm,
            &mut manifest_slot,
            None,
            StylesheetResolveMode::Default,
        );
        assert_eq!(
            sass_res.target,
            Target::Local(root.join("src/_tokens.scss"))
        );
        assert_eq!(sass_res.kinds, oxcruise_core::DepKinds::LOCAL);

        let app_ts = root.join("src/app.ts");
        // `/@/util` matches `/@/*` and resolves to `src/util.ts`.
        assert_eq!(
            resolver
                .resolve(&app_ts, "/@/util", ResolveMode::Esm)
                .target,
            Target::Local(root.join("src/util.ts"))
        );
        // `/@/special/util` selects the more-specific `/@/special/*` -> `missing/*` mapping and
        // must NOT fall back to the broader `/@/*` -> `src/*` pattern.
        assert!(matches!(
            resolver
                .resolve(&app_ts, "/@/special/util", ResolveMode::Esm)
                .target,
            Target::Unresolved(_)
        ));
    }
}

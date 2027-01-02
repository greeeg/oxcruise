//! Static shell script analyzer for `package.json` `"scripts"`.
//!
//! Extracts binary command names and preloaded package names without executing any shell or JS.

use rustc_hash::FxHashSet;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScriptUses {
    pub bins: Vec<String>,
    pub packages: Vec<String>,
}

/// Extract invoked binary names and preloaded package names from `package.json` `"scripts"`.
pub fn extract_script_uses(scripts: &[(String, String)]) -> ScriptUses {
    extract_script_uses_with_own_scripts(scripts, std::iter::empty::<&str>())
}

/// Like [`extract_script_uses`], also treating `extra_own_scripts` as known `package.json` script
/// names so external command configs (such as `vercel.json`) do not mistake `pnpm <script>` for
/// a binary package.
pub fn extract_script_uses_with_own_scripts<'a>(
    scripts: &'a [(String, String)],
    extra_own_scripts: impl IntoIterator<Item = &'a str>,
) -> ScriptUses {
    let mut own_scripts: FxHashSet<&str> = scripts.iter().map(|(k, _)| k.as_str()).collect();
    own_scripts.extend(extra_own_scripts);
    let mut ctx = Ctx {
        own_scripts,
        bins: FxHashSet::default(),
        packages: FxHashSet::default(),
    };
    for (_, body) in scripts {
        ctx.parse_script(body, 0);
    }
    let mut bins: Vec<String> = ctx.bins.into_iter().collect();
    bins.sort();
    let mut packages: Vec<String> = ctx.packages.into_iter().collect();
    packages.sort();
    ScriptUses { bins, packages }
}

const MAX_DEPTH: u8 = 8;

struct Ctx<'a> {
    own_scripts: FxHashSet<&'a str>,
    bins: FxHashSet<String>,
    packages: FxHashSet<String>,
}

impl Ctx<'_> {
    fn parse_script(&mut self, input: &str, depth: u8) {
        if depth >= MAX_DEPTH {
            return;
        }
        let commands = split_commands(input, self, depth);
        for cmd in commands {
            self.analyze_command(&cmd, depth);
        }
    }

    fn analyze_command(&mut self, tokens: &[String], depth: u8) {
        if depth >= MAX_DEPTH || tokens.is_empty() {
            return;
        }
        let mut i = 0;
        // Strip leading shell keywords and modifiers.
        while i < tokens.len() {
            let t = tokens[i].as_str();
            if t == "for" {
                // `for x in a b c` has no command until the next `;`/`\n` (which already split it).
                return;
            }
            if matches!(
                t,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "do"
                    | "done"
                    | "while"
                    | "until"
                    | "!"
                    | "time"
                    | "exec"
                    | "command"
                    | "builtin"
                    | "nohup"
                    | "{"
                    | "}"
            ) {
                i += 1;
                continue;
            }
            if is_env_assignment(t) {
                i += 1;
                continue;
            }
            break;
        }
        if i >= tokens.len() {
            return;
        }

        let raw_cmd = tokens[i].as_str();
        let rest = &tokens[i + 1..];

        // Handle `./node_modules/.bin/<cmd>`, `node_modules\.bin\<cmd>.cmd`, and bare `<cmd>.cmd`.
        let (cmd, explicit_bin) = if let Some(bin) = strip_node_modules_bin(raw_cmd) {
            (bin, true)
        } else if raw_cmd.ends_with("/env") {
            ("env", false)
        } else if raw_cmd.contains('/') || raw_cmd.contains('\\') {
            // Local script path or absolute binary path, not an npm package binary.
            return;
        } else {
            (strip_windows_exe_ext(raw_cmd), false)
        };

        if cmd.is_empty() || cmd.starts_with(['$', '-', '`']) || cmd.contains(char::is_whitespace) {
            return;
        }

        match cmd {
            "env" => self.unwrap_env(rest, depth),
            "timeout" => self.unwrap_timeout(rest, depth),
            "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh" => self.unwrap_shell(rest, depth),
            "npm" => self.handle_npm(rest, depth),
            "npx" | "pnpx" | "bunx" => self.unwrap_exec(rest, depth),
            "pnpm" => self.handle_pnpm(rest, depth),
            "yarn" => self.handle_yarn(rest, depth),
            "bun" => self.handle_bun(rest, depth),
            "node" | "tsx" | "ts-node" | "ts-node-dev" | "esno" | "jiti" => {
                if cmd != "node" {
                    self.bins.insert(cmd.to_string());
                }
                self.extract_preload_flags(rest);
            }
            "cross-env" => {
                self.bins.insert(cmd.to_string());
                let mut j = 0;
                while j < rest.len() && is_env_assignment(&rest[j]) {
                    j += 1;
                }
                self.analyze_command(&rest[j..], depth + 1);
            }
            "cross-env-shell" => {
                self.bins.insert(cmd.to_string());
                let mut j = 0;
                while j + 1 < rest.len() && is_env_assignment(&rest[j]) {
                    j += 1;
                }
                if rest.len().saturating_sub(j) == 1 {
                    self.parse_script(&rest[j], depth + 1);
                } else {
                    self.analyze_command(&rest[j..], depth + 1);
                }
            }
            "dotenv" | "dotenv-cli" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_dotenv(rest, depth);
            }
            "concurrently" | "conc" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_concurrently(rest, depth);
            }
            "nodemon" | "chokidar" | "onchange" | "wait-on" | "watch" | "percy" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_watcher(rest, depth);
            }
            "bumpp" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_bumpp(rest, depth);
            }
            "tsc-watch" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_tsc_watch(rest, depth);
            }
            "pm2" | "pm2-runtime" => {
                self.bins.insert(cmd.to_string());
                self.extract_pm2_flags(rest);
            }
            "jest" => {
                self.bins.insert(cmd.to_string());
                self.extract_jest_cli_flags(rest);
            }
            "nuxt" | "nuxi" => {
                self.bins.insert(cmd.to_string());
                if rest.first().is_some_and(|s| s == "typecheck") {
                    self.packages.insert("vue-tsc".to_string());
                }
            }
            "astro" => {
                self.bins.insert(cmd.to_string());
                if rest.first().is_some_and(|s| s == "check") {
                    self.packages.insert("@astrojs/check".to_string());
                }
            }
            "c8" | "nyc" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_coverage(rest, depth);
            }
            "mocha" => {
                self.bins.insert(cmd.to_string());
                self.extract_preload_flags(rest);
            }
            "start-server-and-test" | "start-test" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_start_server_and_test(rest, depth);
            }
            "babel" | "babel-node" => {
                self.bins.insert(cmd.to_string());
                self.extract_babel_cli_flags(rest);
            }
            "playwright" => {
                self.bins.insert(cmd.to_string());
                self.extract_playwright_cli_flags(rest);
            }
            "postcss" => {
                self.bins.insert(cmd.to_string());
                self.extract_postcss_cli_flags(rest);
            }
            "commitlint" => {
                self.bins.insert(cmd.to_string());
                self.extract_commitlint_cli_flags(rest);
            }
            "vp" => {
                self.bins.insert(cmd.to_string());
                self.handle_vp(rest, depth);
            }
            _ if !explicit_bin && is_builtin_or_system(cmd) => {}
            _ => {
                self.bins.insert(cmd.to_string());
            }
        }
    }

    fn unwrap_env(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                i += 1;
                break;
            }
            if matches!(a, "-u" | "--unset" | "-C" | "--chdir") {
                i += 2;
                continue;
            }
            if a.starts_with('-') || is_env_assignment(a) {
                i += 1;
                continue;
            }
            break;
        }
        if let Some(rest) = args.get(i..) {
            self.analyze_command(rest, depth + 1);
        }
    }

    fn unwrap_timeout(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                i += 1;
                break;
            }
            if matches!(a, "-s" | "--signal" | "-k" | "--kill-after") {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            // First non-flag token is the duration; the command follows it.
            i += 1;
            break;
        }
        if let Some(rest) = args.get(i..) {
            self.analyze_command(rest, depth + 1);
        }
    }

    fn unwrap_shell(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                break;
            }
            if a == "-c" || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c')) {
                if let Some(script) = args.get(i + 1) {
                    self.parse_script(script, depth + 1);
                }
                return;
            }
            if !a.starts_with('-') {
                break;
            }
            i += 1;
        }
    }

    fn handle_npm(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if matches!(a, "--prefix" | "-C" | "-w" | "--workspace" | "--loglevel") {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            break;
        }
        let Some(sub) = args.get(i).map(String::as_str) else {
            return;
        };
        if matches!(sub, "exec" | "x") {
            self.unwrap_exec(&args[i + 1..], depth);
        }
    }

    fn unwrap_exec(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                self.analyze_command(&args[i + 1..], depth + 1);
                return;
            }
            if matches!(a, "-p" | "--package") {
                if let Some(pkg) = args.get(i + 1)
                    && let Some(name) = extract_pkg_from_exec_flag(pkg)
                {
                    self.packages.insert(name);
                }
                i += 2;
                continue;
            }
            if let Some(pkg) = a
                .strip_prefix("--package=")
                .or_else(|| a.strip_prefix("-p="))
            {
                if let Some(name) = extract_pkg_from_exec_flag(pkg) {
                    self.packages.insert(name);
                }
                i += 1;
                continue;
            }
            if matches!(a, "-c" | "--call") {
                if let Some(script) = args.get(i + 1) {
                    self.parse_script(script, depth + 1);
                }
                i += 2;
                continue;
            }
            if let Some(script) = a.strip_prefix("--call=").or_else(|| a.strip_prefix("-c=")) {
                self.parse_script(script, depth + 1);
                i += 1;
                continue;
            }
            if matches!(
                a,
                "-w" | "--workspace" | "-s" | "--shell" | "-n" | "--node-options" | "--userconfig"
            ) {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            self.analyze_command(&args[i..], depth + 1);
            return;
        }
    }

    fn handle_pnpm(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if matches!(
                a,
                "--filter"
                    | "--filter-prod"
                    | "-F"
                    | "--dir"
                    | "-C"
                    | "--reporter"
                    | "--loglevel"
                    | "--workspace-concurrency"
                    | "--test-pattern"
                    | "--changed-files-ignore-pattern"
            ) {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            break;
        }
        let Some(sub) = args.get(i).map(String::as_str) else {
            return;
        };
        if matches!(sub, "exec" | "dlx") {
            self.unwrap_exec(&args[i + 1..], depth);
            return;
        }
        if is_pnpm_subcommand(sub) || self.own_scripts.contains(sub) {
            return;
        }
        self.analyze_command(&args[i..], depth + 1);
    }

    fn handle_yarn(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if matches!(a, "--cwd" | "--mode") {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            break;
        }
        let Some(sub) = args.get(i).map(String::as_str) else {
            return;
        };
        if sub == "workspace" {
            // `yarn workspace <pkg> <cmd...>`
            if i + 2 < args.len() {
                self.handle_yarn(&args[i + 2..], depth + 1);
            }
            return;
        }
        if sub == "workspaces" {
            let Some(next) = args.get(i + 1).map(String::as_str) else {
                return;
            };
            if next == "foreach" {
                let mut j = i + 2;
                while j < args.len() {
                    let a = args[j].as_str();
                    if matches!(
                        a,
                        "-j" | "--jobs" | "--include" | "--exclude" | "--since" | "--from"
                    ) {
                        j += 2;
                        continue;
                    }
                    if a.starts_with('-') {
                        j += 1;
                        continue;
                    }
                    break;
                }
                if j < args.len() {
                    self.handle_yarn(&args[j..], depth + 1);
                }
            }
            return;
        }
        if sub == "run" {
            let mut j = i + 1;
            let mut binaries_only = false;
            while j < args.len() {
                let a = args[j].as_str();
                if a == "--" {
                    j += 1;
                    break;
                }
                if a == "--binaries-only" || a == "-B" {
                    binaries_only = true;
                    j += 1;
                    continue;
                }
                if a.starts_with('-') && !a.starts_with("--") && a[1..].contains('B') {
                    binaries_only = true;
                    j += 1;
                    continue;
                }
                if a.starts_with('-') {
                    j += 1;
                    continue;
                }
                break;
            }
            if let Some(target) = args.get(j).map(String::as_str)
                && (binaries_only || !self.own_scripts.contains(target))
            {
                self.analyze_command(&args[j..], depth + 1);
            }
            return;
        }
        if matches!(sub, "exec" | "dlx") {
            self.unwrap_exec(&args[i + 1..], depth);
            return;
        }
        if sub == "node" {
            self.extract_preload_flags(&args[i + 1..]);
            return;
        }
        if is_yarn_subcommand(sub) || self.own_scripts.contains(sub) {
            return;
        }
        self.analyze_command(&args[i..], depth + 1);
    }

    fn handle_bun(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() && args[i].starts_with('-') {
            let a = args[i].as_str();
            if a == "--" {
                i += 1;
                break;
            }
            if matches!(a, "--preload" | "-r" | "--require" | "--import") {
                if let Some(val) = args.get(i + 1)
                    && let Some(pkg) = oxcruise_core::bare_package_name(val)
                {
                    self.packages.insert(pkg);
                }
                i += 2;
                continue;
            }
            if let Some(val) = a
                .strip_prefix("--preload=")
                .or_else(|| a.strip_prefix("--require="))
                .or_else(|| a.strip_prefix("-r="))
                .or_else(|| a.strip_prefix("--import="))
            {
                if let Some(pkg) = oxcruise_core::bare_package_name(val) {
                    self.packages.insert(pkg);
                }
                i += 1;
                continue;
            }
            if matches!(
                a,
                "--cwd" | "-c" | "--config" | "--env-file" | "--conditions" | "--filter" | "-F"
            ) {
                i += 2;
            } else {
                i += 1;
            }
        }
        let Some(sub) = args.get(i).map(String::as_str) else {
            return;
        };
        if matches!(sub, "x" | "exec") {
            self.unwrap_exec(&args[i + 1..], depth);
        } else if sub == "run" {
            let mut j = i + 1;
            while j < args.len() && args[j].starts_with('-') {
                let a = args[j].as_str();
                if a == "--" {
                    j += 1;
                    break;
                }
                if matches!(a, "--preload" | "-r" | "--require" | "--import") {
                    if let Some(val) = args.get(j + 1)
                        && let Some(pkg) = oxcruise_core::bare_package_name(val)
                    {
                        self.packages.insert(pkg);
                    }
                    j += 2;
                    continue;
                }
                if let Some(val) = a
                    .strip_prefix("--preload=")
                    .or_else(|| a.strip_prefix("--require="))
                    .or_else(|| a.strip_prefix("-r="))
                    .or_else(|| a.strip_prefix("--import="))
                {
                    if let Some(pkg) = oxcruise_core::bare_package_name(val) {
                        self.packages.insert(pkg);
                    }
                    j += 1;
                    continue;
                }
                if matches!(
                    a,
                    "--cwd" | "-c" | "--config" | "--env-file" | "--filter" | "-F"
                ) {
                    j += 2;
                } else {
                    j += 1;
                }
            }
            if let Some(target) = args.get(j).map(String::as_str)
                && !self.own_scripts.contains(target)
                && !looks_like_source_file(target)
            {
                self.analyze_command(&args[j..], depth + 1);
            }
        }
    }

    fn handle_vp(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() && args[i].starts_with('-') {
            if matches!(args[i].as_str(), "--cwd" | "-c" | "--config") {
                i += 2;
            } else {
                i += 1;
            }
        }
        let Some(sub) = args.get(i).map(String::as_str) else {
            return;
        };
        match sub {
            "exec" | "dlx" => self.unwrap_exec(&args[i + 1..], depth),
            "run" => {
                let mut j = i + 1;
                while j < args.len() && args[j].starts_with('-') {
                    j += 1;
                }
                if let Some(target) = args.get(j).map(String::as_str)
                    && !self.own_scripts.contains(target)
                    && !looks_like_source_file(target)
                {
                    self.analyze_command(&args[j..], depth + 1);
                }
            }
            // Built-in Vite+ subcommands (`vp build`, `vp dev`, `vp fmt`, `vp lint`, `vp preview`,
            // `vp test`) are served by `vp` itself, already recorded in `self.bins`.
            "build" | "dev" | "fmt" | "lint" | "preview" | "test" => {}
            _ => {}
        }
    }

    fn unwrap_start_server_and_test(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            if is_url_or_port(a) || self.own_scripts.contains(a) {
                i += 1;
                continue;
            }
            // Multi-word quoted commands (e.g. `"vite dev"` or `"playwright test"`) are parsed
            // as shell scripts; bare single tokens are typically npm script names and are skipped
            // so they are not recorded as missing binaries.
            if a.contains(char::is_whitespace) {
                self.parse_script(a, depth + 1);
            }
            i += 1;
        }
    }

    fn extract_babel_cli_flags(&mut self, args: &[String]) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                break;
            }
            if a == "--presets" {
                if let Some(val) = args.get(i + 1) {
                    for item in val.split(',') {
                        if let Some(pkg) = resolve_babel_shorthand(item.trim(), "preset") {
                            self.packages.insert(pkg);
                        }
                    }
                }
                i += 2;
                continue;
            }
            if let Some(val) = a.strip_prefix("--presets=") {
                for item in val.split(',') {
                    if let Some(pkg) = resolve_babel_shorthand(item.trim(), "preset") {
                        self.packages.insert(pkg);
                    }
                }
                i += 1;
                continue;
            }
            if a == "--plugins" {
                if let Some(val) = args.get(i + 1) {
                    for item in val.split(',') {
                        if let Some(pkg) = resolve_babel_shorthand(item.trim(), "plugin") {
                            self.packages.insert(pkg);
                        }
                    }
                }
                i += 2;
                continue;
            }
            if let Some(val) = a.strip_prefix("--plugins=") {
                for item in val.split(',') {
                    if let Some(pkg) = resolve_babel_shorthand(item.trim(), "plugin") {
                        self.packages.insert(pkg);
                    }
                }
                i += 1;
                continue;
            }
            i += 1;
        }
    }

    fn extract_playwright_cli_flags(&mut self, args: &[String]) {
        let push_reporters = |val: &str, packages: &mut FxHashSet<String>| {
            for item in val.split(',') {
                let r = item.trim();
                if matches!(
                    r,
                    "list"
                        | "line"
                        | "dot"
                        | "html"
                        | "blob"
                        | "json"
                        | "junit"
                        | "github"
                        | "null"
                ) {
                    continue;
                }
                if let Some(pkg) = oxcruise_core::bare_package_name(r) {
                    packages.insert(pkg);
                }
            }
        };
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                break;
            }
            if matches!(a, "--reporter" | "--add-reporter") {
                if let Some(val) = args.get(i + 1) {
                    push_reporters(val, &mut self.packages);
                }
                i += 2;
                continue;
            }
            if let Some(val) = a
                .strip_prefix("--reporter=")
                .or_else(|| a.strip_prefix("--add-reporter="))
            {
                push_reporters(val, &mut self.packages);
            }
            i += 1;
        }
    }

    fn extract_postcss_cli_flags(&mut self, args: &[String]) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                break;
            }
            if matches!(a, "--use" | "-u") {
                i += 1;
                while i < args.len() && !args[i].starts_with('-') {
                    if let Some(pkg) = oxcruise_core::bare_package_name(&args[i]) {
                        self.packages.insert(pkg);
                    }
                    i += 1;
                }
                continue;
            }
            if matches!(a, "--parser" | "--syntax" | "--stringifier") {
                if let Some(val) = args.get(i + 1)
                    && let Some(pkg) = oxcruise_core::bare_package_name(val)
                {
                    self.packages.insert(pkg);
                }
                i += 2;
                continue;
            }
            for prefix in ["--use=", "-u=", "--parser=", "--syntax=", "--stringifier="] {
                if let Some(val) = a.strip_prefix(prefix)
                    && let Some(pkg) = oxcruise_core::bare_package_name(val)
                {
                    self.packages.insert(pkg);
                }
            }
            i += 1;
        }
    }

    fn extract_commitlint_cli_flags(&mut self, args: &[String]) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                break;
            }
            if matches!(a, "--extends" | "-x") {
                if let Some(val) = args.get(i + 1) {
                    for item in val.split(',') {
                        if let Some(pkg) = resolve_commitlint_extends(item.trim()) {
                            self.packages.insert(pkg);
                        }
                    }
                }
                i += 2;
                continue;
            }
            if matches!(a, "--format" | "--parser-preset") {
                if let Some(val) = args.get(i + 1) {
                    for item in val.split(',') {
                        if let Some(pkg) = oxcruise_core::bare_package_name(item.trim()) {
                            self.packages.insert(pkg);
                        }
                    }
                }
                i += 2;
                continue;
            }
            if let Some(val) = a
                .strip_prefix("--extends=")
                .or_else(|| a.strip_prefix("-x="))
            {
                for item in val.split(',') {
                    if let Some(pkg) = resolve_commitlint_extends(item.trim()) {
                        self.packages.insert(pkg);
                    }
                }
                i += 1;
                continue;
            }
            for prefix in ["--format=", "--parser-preset="] {
                if let Some(val) = a.strip_prefix(prefix) {
                    for item in val.split(',') {
                        if let Some(pkg) = oxcruise_core::bare_package_name(item.trim()) {
                            self.packages.insert(pkg);
                        }
                    }
                }
            }
            i += 1;
        }
    }

    fn extract_preload_flags(&mut self, args: &[String]) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                break;
            }
            if matches!(
                a,
                "-r" | "--require"
                    | "--import"
                    | "--loader"
                    | "--experimental-loader"
                    | "--preload"
            ) {
                if let Some(val) = args.get(i + 1)
                    && let Some(pkg) = oxcruise_core::bare_package_name(val)
                {
                    self.packages.insert(pkg);
                }
                i += 2;
                continue;
            }
            if a == "--test-reporter" {
                if let Some(val) = args.get(i + 1)
                    && !matches!(val.as_str(), "spec" | "tap" | "dot" | "junit" | "lcov")
                    && let Some(pkg) = oxcruise_core::bare_package_name(val)
                {
                    self.packages.insert(pkg);
                }
                i += 2;
                continue;
            }
            if let Some(val) = a.strip_prefix("--test-reporter=") {
                if !matches!(val, "spec" | "tap" | "dot" | "junit" | "lcov")
                    && let Some(pkg) = oxcruise_core::bare_package_name(val)
                {
                    self.packages.insert(pkg);
                }
                i += 1;
                continue;
            }
            if matches!(
                a,
                "--conditions"
                    | "-C"
                    | "--env-file"
                    | "--env-file-if-exists"
                    | "--test-reporter-destination"
                    | "--test-name-pattern"
                    | "--test-shard"
                    | "--redirect-warnings"
                    | "--diagnostic-dir"
                    | "--heapsnapshot-signal"
                    | "--inspect-port"
                    | "--max-http-header-size"
                    | "--input-type"
                    | "--title"
                    | "-e"
                    | "--eval"
                    | "-p"
                    | "--print"
            ) {
                i += 2;
                continue;
            }
            for prefix in [
                "--require=",
                "-r=",
                "--import=",
                "--loader=",
                "--experimental-loader=",
                "--preload=",
            ] {
                if let Some(val) = a.strip_prefix(prefix)
                    && let Some(pkg) = oxcruise_core::bare_package_name(val)
                {
                    self.packages.insert(pkg);
                }
            }
            i += 1;
        }
    }

    fn unwrap_dotenv(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                self.analyze_command(&args[i + 1..], depth + 1);
                return;
            }
            if matches!(a, "-e" | "-v" | "-c" | "-p") {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            self.analyze_command(&args[i..], depth + 1);
            return;
        }
    }

    fn unwrap_concurrently(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                for arg in &args[i + 1..] {
                    self.parse_script(arg, depth + 1);
                }
                return;
            }
            if matches!(
                a,
                "-n" | "--names"
                    | "-c"
                    | "--prefix-colors"
                    | "-p"
                    | "--prefix"
                    | "-m"
                    | "--max-processes"
                    | "-s"
                    | "--success"
                    | "-t"
                    | "--timestamp-format"
                    | "--name-separator"
                    | "--prefix-length"
                    | "-l"
                    | "--restart-tries"
                    | "--restart-after"
                    | "--default-input-target"
                    | "--hide"
                    | "--cwd"
            ) {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            self.parse_script(a, depth + 1);
            i += 1;
        }
    }

    fn unwrap_watcher(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                self.analyze_command(&args[i + 1..], depth + 1);
                return;
            }
            if matches!(a, "--exec" | "-x" | "-c" | "--cmd") {
                if let Some(script) = args.get(i + 1) {
                    self.parse_script(script, depth + 1);
                }
                i += 2;
                continue;
            }
            for prefix in ["--exec=", "-x=", "-c=", "--cmd="] {
                if let Some(script) = a.strip_prefix(prefix) {
                    self.parse_script(script, depth + 1);
                }
            }
            i += 1;
        }
    }

    fn unwrap_bumpp(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if matches!(a, "--execute" | "-x") {
                if let Some(script) = args.get(i + 1) {
                    self.parse_script(script, depth + 1);
                }
                i += 2;
                continue;
            }
            if let Some(script) = a
                .strip_prefix("--execute=")
                .or_else(|| a.strip_prefix("-x="))
            {
                self.parse_script(script, depth + 1);
            }
            i += 1;
        }
    }

    fn unwrap_tsc_watch(&mut self, args: &[String], depth: u8) {
        const HOOKS: &[&str] = &[
            "--onSuccess",
            "--onFailure",
            "--onFirstSuccess",
            "--onCompilationStarted",
            "--onCompilationComplete",
        ];
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if HOOKS.contains(&a) {
                if let Some(script) = args.get(i + 1) {
                    self.parse_script(script, depth + 1);
                }
                i += 2;
                continue;
            }
            for hook in HOOKS {
                if let Some(rest) = a.strip_prefix(hook)
                    && let Some(script) = rest.strip_prefix('=')
                {
                    self.parse_script(script, depth + 1);
                }
            }
            i += 1;
        }
    }

    fn extract_pm2_flags(&mut self, args: &[String]) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            let interp = if a == "--interpreter" {
                i += 2;
                args.get(i - 1).map(String::as_str)
            } else {
                i += 1;
                a.strip_prefix("--interpreter=")
            };
            if let Some(bin) = interp {
                let bin = strip_windows_exe_ext(bin);
                if !bin.is_empty()
                    && !bin.starts_with(['.', '/', '-'])
                    && !is_builtin_or_system(bin)
                    && bin != "node"
                {
                    self.bins.insert(bin.to_string());
                }
            }
        }
    }

    fn extract_jest_cli_flags(&mut self, args: &[String]) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            let (flag, val) = if let Some((f, v)) = a.split_once('=') {
                i += 1;
                (f, Some(v))
            } else if matches!(
                a,
                "--env"
                    | "--testEnvironment"
                    | "--reporters"
                    | "--setupFiles"
                    | "--setupFilesAfterEnv"
                    | "--testResultsProcessor"
            ) {
                i += 2;
                (a, args.get(i - 1).map(String::as_str))
            } else {
                i += 1;
                continue;
            };
            let Some(val) = val else { continue };
            match flag {
                "--env" | "--testEnvironment" => {
                    if !matches!(val, "node" | "jsdom") {
                        if let Some(pkg) = oxcruise_core::bare_package_name(val) {
                            if !pkg.starts_with("jest-environment-") && !pkg.starts_with('@') {
                                self.packages.insert(format!("jest-environment-{pkg}"));
                            }
                            self.packages.insert(pkg);
                        }
                    } else if val == "jsdom" {
                        self.packages.insert("jest-environment-jsdom".to_string());
                    }
                }
                "--reporters" => {
                    for part in val.split(',') {
                        let p = part.trim();
                        if !matches!(p, "" | "default" | "summary" | "github-actions")
                            && let Some(pkg) = oxcruise_core::bare_package_name(p)
                        {
                            self.packages.insert(pkg);
                        }
                    }
                }
                "--setupFiles" | "--setupFilesAfterEnv" | "--testResultsProcessor" => {
                    for part in val.split(',') {
                        if let Some(pkg) = oxcruise_core::bare_package_name(part.trim()) {
                            self.packages.insert(pkg);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn unwrap_coverage(&mut self, args: &[String], depth: u8) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                self.analyze_command(&args[i + 1..], depth + 1);
                return;
            }
            if matches!(
                a,
                "-r" | "--reporter"
                    | "-o"
                    | "--reports-dir"
                    | "--report-dir"
                    | "--temp-directory"
                    | "--temp-dir"
                    | "-n"
                    | "--include"
                    | "-x"
                    | "--exclude"
                    | "-e"
                    | "--extension"
                    | "--cwd"
                    | "--lines"
                    | "--branches"
                    | "--functions"
                    | "--statements"
                    | "--watermarks"
                    | "--src"
                    | "--config"
            ) {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            self.analyze_command(&args[i..], depth + 1);
            return;
        }
    }
}

/// Split a shell command line into simple commands (token lists), recursively parsing any
/// `$(...)` or `` `...` `` command substitutions encountered along the way.
fn split_commands(input: &str, ctx: &mut Ctx<'_>, depth: u8) -> Vec<Vec<String>> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut commands: Vec<Vec<String>> = vec![];
    let mut current: Vec<String> = vec![];
    let mut token = String::new();
    let mut has_token = false;
    let mut skip_next_token = false;

    let flush_token = |token: &mut String,
                       has_token: &mut bool,
                       skip_next_token: &mut bool,
                       current: &mut Vec<String>| {
        if *has_token {
            let t = std::mem::take(token);
            *has_token = false;
            if *skip_next_token {
                *skip_next_token = false;
            } else {
                current.push(t);
            }
        }
    };

    let flush_cmd =
        |current: &mut Vec<String>, skip_next_token: &mut bool, commands: &mut Vec<Vec<String>>| {
            *skip_next_token = false;
            if !current.is_empty() {
                commands.push(std::mem::take(current));
            }
        };

    while i < len {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' => {
                flush_token(
                    &mut token,
                    &mut has_token,
                    &mut skip_next_token,
                    &mut current,
                );
                i += 1;
            }
            b'\n' | b';' | b'(' | b')' => {
                flush_token(
                    &mut token,
                    &mut has_token,
                    &mut skip_next_token,
                    &mut current,
                );
                flush_cmd(&mut current, &mut skip_next_token, &mut commands);
                i += 1;
            }
            b'#' if !has_token => {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'&' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    // `&>` or `&>>` redirection
                    flush_token(
                        &mut token,
                        &mut has_token,
                        &mut skip_next_token,
                        &mut current,
                    );
                    i += 2;
                    if bytes.get(i) == Some(&b'>') {
                        i += 1;
                    }
                    skip_next_token = true;
                } else {
                    flush_token(
                        &mut token,
                        &mut has_token,
                        &mut skip_next_token,
                        &mut current,
                    );
                    flush_cmd(&mut current, &mut skip_next_token, &mut commands);
                    i += if bytes.get(i + 1) == Some(&b'&') {
                        2
                    } else {
                        1
                    };
                }
            }
            b'|' => {
                flush_token(
                    &mut token,
                    &mut has_token,
                    &mut skip_next_token,
                    &mut current,
                );
                flush_cmd(&mut current, &mut skip_next_token, &mut commands);
                i += if bytes.get(i + 1) == Some(&b'|') {
                    2
                } else {
                    1
                };
            }
            b'>' | b'<' => {
                // If the token so far is solely a file descriptor digit (e.g. `2>`), drop it.
                if has_token && token.len() == 1 && token.as_bytes()[0].is_ascii_digit() {
                    token.clear();
                    has_token = false;
                } else {
                    flush_token(
                        &mut token,
                        &mut has_token,
                        &mut skip_next_token,
                        &mut current,
                    );
                }
                let next = bytes.get(i + 1).copied();
                if next == Some(b'&') {
                    // `2>&1` or `<&0`: skip target fd digits immediately.
                    i += 2;
                    while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'-') {
                        i += 1;
                    }
                } else {
                    i += 1;
                    if matches!(next, Some(b'>' | b'<')) {
                        i += 1;
                    }
                    skip_next_token = true;
                }
            }
            b'\'' => {
                has_token = true;
                i += 1;
                let start = i;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                token.push_str(&input[start..i]);
                if i < len {
                    i += 1;
                }
            }
            b'"' => {
                has_token = true;
                i += 1;
                while i < len && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < len {
                        let next = bytes[i + 1];
                        if matches!(next, b'"' | b'\\' | b'$' | b'`') {
                            token.push(next as char);
                            i += 2;
                            continue;
                        }
                        if next == b'\n' {
                            i += 2;
                            continue;
                        }
                        if next == b'\r' && bytes.get(i + 2) == Some(&b'\n') {
                            i += 3;
                            continue;
                        }
                    }
                    if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'(') {
                        if bytes.get(i + 2) == Some(&b'(') {
                            let end = scan_arith_subst(input, i + 3);
                            token.push_str(&input[i..end]);
                            i = end;
                            continue;
                        }
                        let (inner, end) = scan_cmd_subst(input, i + 2);
                        ctx.parse_script(inner, depth + 1);
                        token.push_str(&input[i..end]);
                        i = end;
                        continue;
                    }
                    if bytes[i] == b'`' {
                        let (inner, end) = scan_backtick(input, i + 1);
                        ctx.parse_script(inner, depth + 1);
                        token.push_str(&input[i..end]);
                        i = end;
                        continue;
                    }
                    let Some(ch) = input[i..].chars().next() else {
                        break;
                    };
                    token.push(ch);
                    i += ch.len_utf8();
                }
                if i < len {
                    i += 1;
                }
            }
            b'\\' => {
                if i + 1 < len {
                    let next = bytes[i + 1];
                    if next == b'\n' {
                        i += 2;
                    } else if next == b'\r' && bytes.get(i + 2) == Some(&b'\n') {
                        i += 3;
                    } else if matches!(
                        next,
                        b' ' | b'\t'
                            | b'"'
                            | b'\''
                            | b'\\'
                            | b';'
                            | b'&'
                            | b'|'
                            | b'('
                            | b')'
                            | b'<'
                            | b'>'
                            | b'$'
                            | b'`'
                            | b'#'
                    ) {
                        has_token = true;
                        token.push(next as char);
                        i += 2;
                    } else if is_windows_path_backslash(&token, &bytes[i + 1..]) {
                        // Preserve Windows path separators such as `node_modules\.bin\vite.cmd`.
                        has_token = true;
                        token.push('\\');
                        i += 1;
                    } else {
                        // Unquoted POSIX escape (e.g. `\eslint` to bypass a shell alias).
                        has_token = true;
                        let Some(ch) = input[i + 1..].chars().next() else {
                            break;
                        };
                        token.push(ch);
                        i += 1 + ch.len_utf8();
                    }
                } else {
                    i += 1;
                }
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                has_token = true;
                if bytes.get(i + 2) == Some(&b'(') {
                    let end = scan_arith_subst(input, i + 3);
                    token.push_str(&input[i..end]);
                    i = end;
                } else {
                    let (inner, end) = scan_cmd_subst(input, i + 2);
                    ctx.parse_script(inner, depth + 1);
                    token.push_str(&input[i..end]);
                    i = end;
                }
            }
            b'`' => {
                has_token = true;
                let (inner, end) = scan_backtick(input, i + 1);
                ctx.parse_script(inner, depth + 1);
                token.push_str(&input[i..end]);
                i = end;
            }
            _ => {
                has_token = true;
                let Some(ch) = input[i..].chars().next() else {
                    break;
                };
                token.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    flush_token(
        &mut token,
        &mut has_token,
        &mut skip_next_token,
        &mut current,
    );
    flush_cmd(&mut current, &mut skip_next_token, &mut commands);
    commands
}

/// Scan POSIX arithmetic expansion `$((...))` starting right after `$((`; returns index after
/// closing `))`. Never parses arithmetic tokens as shell commands.
fn scan_arith_subst(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut nested = 0u32;
    while i < len {
        match bytes[i] {
            b'(' => {
                nested += 1;
                i += 1;
            }
            b')' => {
                if nested == 0 && bytes.get(i + 1) == Some(&b')') {
                    return i + 2;
                }
                nested = nested.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    len
}

/// Scan `$(...)` starting right after `$(`; returns `(inner, index_after_closing_paren)`.
fn scan_cmd_subst(input: &str, start: usize) -> (&str, usize) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut paren_depth = 1u32;
    let mut in_single = false;
    let mut in_double = false;
    while i < len {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < len => i += 2,
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    return (&input[start..i], i + 1);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    (&input[start..len], len)
}

/// Scan `` `...` `` starting right after opening backtick; returns `(inner, index_after_closing_backtick)`.
fn scan_backtick(input: &str, start: usize) -> (&str, usize) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = start;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            return (&input[start..i], i + 1);
        }
        i += 1;
    }
    (&input[start..len], len)
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn looks_like_source_file(token: &str) -> bool {
    token.contains('/')
        || token.contains('\\')
        || [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"]
            .iter()
            .any(|ext| token.ends_with(ext))
}

fn is_url_or_port(token: &str) -> bool {
    token.starts_with("http://")
        || token.starts_with("https://")
        || token.starts_with("http-get://")
        || token.starts_with("tcp:")
        || token.starts_with(':')
        || (!token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()))
}

/// Normalize Commitlint `--extends` / `-x` config shorthands matching `@commitlint/resolve-extends`:
/// - `conventional` -> `commitlint-config-conventional`
/// - `commitlint-config-conventional` -> `commitlint-config-conventional`
/// - `@scope` -> `@scope/commitlint-config`
/// - `@commitlint/config-conventional` -> `@commitlint/config-conventional`
fn resolve_commitlint_extends(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.starts_with(['.', '/', '~', '$']) || raw.contains(':') {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('@') {
        if rest.is_empty() {
            return None;
        }
        return if rest.contains('/') {
            oxcruise_core::bare_package_name(raw)
        } else {
            Some(format!("@{rest}/commitlint-config"))
        };
    }
    let first = raw.split('/').next().unwrap_or(raw);
    if first.is_empty() {
        return None;
    }
    if first == "commitlint-config" || first.starts_with("commitlint-config-") {
        Some(first.to_string())
    } else {
        Some(format!("commitlint-config-{first}"))
    }
}

fn resolve_babel_shorthand(raw: &str, kind: &str) -> Option<String> {
    if raw.is_empty() || raw.starts_with(['.', '/', '~', '$']) {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("module:") {
        return oxcruise_core::bare_package_name(rest);
    }
    if raw.contains(':') {
        return None;
    }
    let (babel_prefix, babel_exact, short_prefix) = match kind {
        "preset" => ("babel-preset-", "babel-preset", "preset-"),
        "plugin" => ("babel-plugin-", "babel-plugin", "plugin-"),
        _ => return None,
    };
    if let Some(rest) = raw.strip_prefix('@') {
        let Some((scope, name_and_sub)) = rest.split_once('/') else {
            return Some(format!("@{rest}/{babel_exact}"));
        };
        // Subpath imports (`@acme/tooling/babel`) bypass Babel prefix insertion.
        if let Some((pkg, _)) = name_and_sub.split_once('/') {
            return (!scope.is_empty() && !pkg.is_empty()).then(|| format!("@{scope}/{pkg}"));
        }
        let name = name_and_sub;
        if scope == "babel" {
            if name.starts_with(short_prefix) || name.starts_with(babel_prefix) {
                return Some(format!("@babel/{name}"));
            }
            return Some(format!("@babel/{short_prefix}{name}"));
        }
        if name.starts_with(babel_prefix) || name == babel_exact {
            return Some(format!("@{scope}/{name}"));
        }
        return Some(format!("@{scope}/{babel_prefix}{name}"));
    }
    // Unscoped subpath imports (`tooling/babel`) bypass Babel prefix insertion.
    if let Some((pkg, _)) = raw.split_once('/') {
        return (!pkg.is_empty()).then(|| pkg.to_string());
    }
    if raw.starts_with(babel_prefix) {
        Some(raw.to_string())
    } else {
        Some(format!("{babel_prefix}{raw}"))
    }
}

/// Returns true when an unquoted `\` followed by a non-metacharacter is likely a Windows path
/// separator (e.g. `node_modules\.bin\vite.cmd`, `.\scripts\build.js`, `\dir\tool.exe`) rather
/// than a POSIX leading command escape (e.g. `\eslint`).
fn is_windows_path_backslash(prefix: &str, rest: &[u8]) -> bool {
    if !prefix.is_empty() {
        return true;
    }
    for &b in rest {
        if b == b'\\' {
            return true;
        }
        if matches!(
            b,
            b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
        ) {
            break;
        }
    }
    false
}

fn strip_windows_exe_ext(cmd: &str) -> &str {
    for ext in [".cmd", ".bat", ".exe", ".ps1"] {
        if let Some(split) = cmd.len().checked_sub(ext.len())
            && split > 0
            && cmd.as_bytes()[split..].eq_ignore_ascii_case(ext.as_bytes())
        {
            // Safe: `ext` is ASCII, so a matching suffix always starts on a UTF-8 char boundary.
            return &cmd[..split];
        }
    }
    cmd
}

fn strip_node_modules_bin(cmd: &str) -> Option<&str> {
    let mut cur = cmd;
    while let Some(rest) = cur
        .strip_prefix("./")
        .or_else(|| cur.strip_prefix(".\\"))
        .or_else(|| cur.strip_prefix("../"))
        .or_else(|| cur.strip_prefix("..\\"))
    {
        cur = rest;
    }
    let rest = cur
        .strip_prefix("node_modules/.bin/")
        .or_else(|| cur.strip_prefix("node_modules\\.bin\\"))?;
    let bin = strip_windows_exe_ext(rest);
    (!bin.is_empty() && !bin.contains('/') && !bin.contains('\\')).then_some(bin)
}

/// Extract package name from `-p pkg@1.0.0` or `-p @scope/pkg@^2`.
fn extract_pkg_from_exec_flag(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() || spec.starts_with(['.', '/', '~', '$', '-']) || spec.contains(':') {
        return None;
    }
    let name = if let Some(rest) = spec.strip_prefix('@') {
        let (scope, after_scope) = rest.split_once('/')?;
        let pkg = after_scope.split('@').next().unwrap_or(after_scope);
        let pkg = pkg.split('/').next().unwrap_or(pkg);
        if scope.is_empty() || pkg.is_empty() {
            return None;
        }
        format!("@{scope}/{pkg}")
    } else {
        let pkg = spec.split('@').next().unwrap_or(spec);
        let pkg = pkg.split('/').next().unwrap_or(pkg);
        if pkg.is_empty() {
            return None;
        }
        pkg.to_string()
    };
    Some(name)
}

fn is_pnpm_subcommand(sub: &str) -> bool {
    matches!(
        sub,
        "run"
            | "test"
            | "t"
            | "tst"
            | "start"
            | "install"
            | "i"
            | "add"
            | "remove"
            | "rm"
            | "uninstall"
            | "un"
            | "update"
            | "up"
            | "publish"
            | "pack"
            | "audit"
            | "store"
            | "config"
            | "init"
            | "link"
            | "ln"
            | "unlink"
            | "ls"
            | "list"
            | "outdated"
            | "prune"
            | "rebuild"
            | "rb"
            | "why"
            | "dedupe"
            | "patch"
            | "patch-commit"
            | "patch-remove"
            | "deploy"
            | "fetch"
            | "env"
            | "setup"
            | "self-update"
            | "root"
            | "bin"
            | "import"
            | "licenses"
            | "server"
            | "create"
            | "approve-builds"
            | "change"
            | "deprecate"
            | "dist-tag"
            | "undeprecate"
            | "help"
    )
}

fn is_yarn_subcommand(sub: &str) -> bool {
    matches!(
        sub,
        "run"
            | "test"
            | "start"
            | "install"
            | "add"
            | "remove"
            | "up"
            | "upgrade"
            | "upgrade-interactive"
            | "publish"
            | "pack"
            | "version"
            | "audit"
            | "cache"
            | "config"
            | "init"
            | "link"
            | "unlink"
            | "list"
            | "info"
            | "why"
            | "outdated"
            | "check"
            | "autoclean"
            | "global"
            | "licenses"
            | "login"
            | "logout"
            | "owner"
            | "policies"
            | "tag"
            | "team"
            | "versions"
            | "whoami"
            | "set"
            | "plugin"
            | "constraints"
            | "dedupe"
            | "patch"
            | "patch-commit"
            | "npm"
            | "rebuild"
            | "stage"
            | "unplug"
            | "bin"
            | "create"
            | "help"
    )
}

fn is_builtin_or_system(cmd: &str) -> bool {
    matches!(
        cmd,
        // Shell builtins
        "cd" | "echo"
            | "printf"
            | "export"
            | "unset"
            | "set"
            | "shift"
            | "exit"
            | "return"
            | "true"
            | "false"
            | "test"
            | "["
            | "[["
            | "read"
            | "eval"
            | "source"
            | "."
            | "alias"
            | "unalias"
            | "type"
            | "wait"
            | "trap"
            | "umask"
            | "ulimit"
            | "jobs"
            | "fg"
            | "bg"
            | "disown"
            | "hash"
            | "help"
            | "history"
            | "let"
            | "local"
            | "declare"
            | "typeset"
            | "readonly"
            | "getopts"
            | "pushd"
            | "popd"
            | "dirs"
            | "pwd"
            | "colon"
            | ":"
            // Standard POSIX / OS utilities
            | "rm"
            | "rmdir"
            | "unlink"
            | "cp"
            | "mv"
            | "mkdir"
            | "touch"
            | "cat"
            | "ls"
            | "ln"
            | "chmod"
            | "chown"
            | "chgrp"
            | "chflags"
            | "file"
            | "xattr"
            | "which"
            | "whereis"
            | "find"
            | "grep"
            | "egrep"
            | "fgrep"
            | "sed"
            | "awk"
            | "cut"
            | "sort"
            | "uniq"
            | "wc"
            | "head"
            | "tail"
            | "tr"
            | "tee"
            | "xargs"
            | "diff"
            | "patch"
            | "tar"
            | "gzip"
            | "gunzip"
            | "zip"
            | "unzip"
            | "curl"
            | "wget"
            | "git"
            | "ssh"
            | "scp"
            | "rsync"
            | "docker"
            | "docker-compose"
            | "podman"
            | "make"
            | "cmake"
            | "cargo"
            | "rustc"
            | "rustup"
            | "go"
            | "python"
            | "python3"
            | "pip"
            | "pip3"
            | "ruby"
            | "bundle"
            | "java"
            | "javac"
            | "mvn"
            | "gradle"
            | "dotnet"
            | "php"
            | "composer"
            | "sleep"
            | "kill"
            | "pkill"
            | "killall"
            | "ps"
            | "top"
            | "date"
            | "uname"
            | "whoami"
            | "id"
            | "hostname"
            | "basename"
            | "dirname"
            | "realpath"
            | "readlink"
            | "mktemp"
            | "yes"
            | "seq"
            | "expr"
            | "bc"
            | "jq"
            | "yq"
            | "open"
            | "xdg-open"
            | "pbcopy"
            | "pbpaste"
            | "sips"
            | "iconutil"
            | "spctl"
            | "hdiutil"
            | "lipo"
            | "clear"
            | "tput"
            | "stty"
            | "sudo"
            | "su"
            | "install"
            | "strip"
            | "cc"
            | "gcc"
            | "clang"
            | "g++"
            | "clang++"
            | "just"
            | "nix"
            | "brew"
            | "apt"
            | "apt-get"
            | "yum"
            | "dnf"
            | "pacman"
            | "apk"
            | "corepack"
            | "nvm"
            | "fnm"
            | "volta"
            | "asdf"
            | "mise"
            | "deno"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(scripts: &[(&str, &str)]) -> ScriptUses {
        let pairs: Vec<(String, String)> = scripts
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        extract_script_uses(&pairs)
    }

    #[test]
    fn shell_separators_pipelines_subshells_quotes_and_comments() {
        let u = uses(&[
            (
                "build",
                "rm -rf dist && (tsc --noEmit || echo fail) ; vite build | tee build.log # comment\n# full line comment\noxlint src 2>&1 > /dev/null",
            ),
            ("subst", "echo \"$(vitest --version)\" && `eslint -v`"),
        ]);
        assert_eq!(u.bins, ["eslint", "oxlint", "tsc", "vite", "vitest"]);
        assert!(u.packages.is_empty());
    }

    #[test]
    fn env_prefixes_and_cli_wrappers() {
        let u = uses(&[
            ("a", "NODE_ENV=production cross-env FOO=bar vite build"),
            ("b", "cross-env-shell 'NODE_ENV=test jest && tsc'"),
            ("c", "dotenv -e .env.local -- prisma migrate dev"),
            (
                "d",
                "concurrently -n api,web \"vite dev\" \"nodemon --exec 'tsx src/server.ts'\"",
            ),
            ("e", "c8 --reporter=lcov -- mocha -r ts-node/register"),
            ("f", "nyc -r html ava"),
            (
                "g",
                "env FOO=1 timeout -s TERM 30s sh -c 'eslint . && prettier --check .'",
            ),
        ]);
        assert_eq!(
            u.bins,
            [
                "ava",
                "c8",
                "concurrently",
                "cross-env",
                "cross-env-shell",
                "dotenv",
                "eslint",
                "jest",
                "mocha",
                "nodemon",
                "nyc",
                "prettier",
                "prisma",
                "tsc",
                "tsx",
                "vite",
            ]
        );
        assert_eq!(u.packages, ["ts-node"]);
    }

    #[test]
    fn package_manager_wrappers_and_own_scripts() {
        let u = uses(&[
            ("build", "tsc"),
            ("a", "npx -y -p @scope/cli@1.2.3 -p rimraf@5 rimraf dist"),
            ("b", "pnpx --call 'oxfmt --check .'"),
            ("c", "bunx vitest run"),
            ("d", "npm exec -- eslint ."),
            ("e", "pnpm --filter web exec playwright test"),
            ("f", "pnpm dlx storybook dev"),
            ("g", "pnpm build && pnpm oxlint"),
            ("h", "yarn workspace web jest && yarn build"),
            ("i", "yarn workspaces foreach -pt run build"),
            ("j", "yarn exec prettier --write ."),
            ("k", "npm run build && pnpm run build && yarn run build"),
        ]);
        assert_eq!(
            u.bins,
            [
                "eslint",
                "jest",
                "oxfmt",
                "oxlint",
                "playwright",
                "prettier",
                "rimraf",
                "storybook",
                "tsc",
                "vitest",
            ]
        );
        assert_eq!(u.packages, ["@scope/cli", "rimraf"]);
    }

    #[test]
    fn runtime_preload_flags_and_node_modules_bin() {
        let u = uses(&[
            (
                "a",
                "node -r dotenv/config --import @swc-node/register/esm --loader ts-node/esm --require=./local.js src/index.js",
            ),
            ("b", "tsx --import reflect-metadata src/main.ts"),
            ("c", "./node_modules/.bin/tsc --noEmit"),
            ("d", "node_modules/.bin/vitest run"),
            ("e", "./scripts/custom.sh && /usr/local/bin/mytool"),
        ]);
        assert_eq!(u.bins, ["tsc", "tsx", "vitest"]);
        assert_eq!(
            u.packages,
            [
                "@swc-node/register",
                "dotenv",
                "reflect-metadata",
                "ts-node"
            ]
        );
    }

    #[test]
    fn bun_yarn_node_pnpm_start_server_and_tool_cli_flags() {
        let u = uses(&[
            ("dev", "vite dev"),
            ("test:e2e", "playwright test"),
            (
                "a",
                "bun --preload dotenv/config --require=@swc/register run vitest",
            ),
            ("b", "bun run dev && bun run src/script.ts"),
            (
                "c",
                "yarn node --conditions development --env-file .env --test-reporter custom-reporter -r ts-node/register src/app.js",
            ),
            (
                "d",
                "pnpm -r exec eslint . && pnpm -C apps/web exec tsc --noEmit && pnpm -w run dev",
            ),
            (
                "e",
                "start-server-and-test dev http://localhost:3000 test:e2e",
            ),
            (
                "f",
                "start-server-and-test \"astro dev\" :4321 \"cypress run\"",
            ),
            (
                "g",
                "babel src --presets @babel/env,react --plugins=@babel/transform-runtime,my-plugin",
            ),
            (
                "h",
                "playwright test --reporter=list,allure-playwright --add-reporter @org/pw-reporter",
            ),
            (
                "i",
                "postcss src.css --use autoprefixer cssnano --parser postcss-scss --syntax=postcss-less",
            ),
            (
                "j",
                "commitlint --extends @commitlint/config-conventional --format @commitlint/format --parser-preset conventional-changelog-atom",
            ),
            ("k", "vp build && vp test && vp exec rimraf dist"),
        ]);
        for expected_bin in [
            "astro",
            "babel",
            "commitlint",
            "cypress",
            "eslint",
            "playwright",
            "postcss",
            "rimraf",
            "start-server-and-test",
            "tsc",
            "vite",
            "vitest",
            "vp",
        ] {
            assert!(
                u.bins.iter().any(|b| b == expected_bin),
                "missing bin `{expected_bin}` in {:?}",
                u.bins
            );
        }
        assert!(
            !u.bins.iter().any(|b| b == "dev" || b == "test:e2e"),
            "{:?}",
            u.bins
        );
        for expected_pkg in [
            "@babel/plugin-transform-runtime",
            "@babel/preset-env",
            "@commitlint/config-conventional",
            "@commitlint/format",
            "@org/pw-reporter",
            "@swc/register",
            "allure-playwright",
            "autoprefixer",
            "babel-plugin-my-plugin",
            "babel-preset-react",
            "conventional-changelog-atom",
            "cssnano",
            "custom-reporter",
            "dotenv",
            "postcss-less",
            "postcss-scss",
            "ts-node",
        ] {
            assert!(
                u.packages.iter().any(|p| p == expected_pkg),
                "missing pkg `{expected_pkg}` in {:?}",
                u.packages
            );
        }
    }

    #[test]
    fn malformed_wrappers_and_commitlint_babel_normalizations() {
        // Malformed trailing value-taking flags must never panic.
        let _ = uses(&[
            ("a", "env -u"),
            ("b", "bun run env -u"),
            ("c", "timeout -s"),
            ("d", "vp run env -C"),
            (
                "e",
                "start-server-and-test \"timeout -k\" 3000 \"env --unset\"",
            ),
        ]);

        // Commitlint `--extends` / `-x` normalizes shorthand configs while keeping `--format` /
        // `--parser-preset` literal.
        let cl = uses(&[
            ("cl1", "commitlint --extends conventional -x=@acme"),
            (
                "cl2",
                "commitlint --extends=commitlint-config-lerna --format my-fmt --parser-preset my-preset",
            ),
        ]);
        assert!(
            cl.packages
                .contains(&"commitlint-config-conventional".to_string()),
            "{:?}",
            cl.packages
        );
        assert!(
            cl.packages.contains(&"@acme/commitlint-config".to_string()),
            "{:?}",
            cl.packages
        );
        assert!(
            cl.packages.contains(&"commitlint-config-lerna".to_string()),
            "{:?}",
            cl.packages
        );
        assert!(
            cl.packages.contains(&"my-fmt".to_string()),
            "{:?}",
            cl.packages
        );
        assert!(
            cl.packages.contains(&"my-preset".to_string()),
            "{:?}",
            cl.packages
        );
        assert!(
            !cl.packages.contains(&"conventional".to_string()),
            "{:?}",
            cl.packages
        );

        // Babel preserves package subpaths without inserting `babel-plugin-` / `babel-preset-`.
        let babel = uses(&[(
            "b",
            "babel src --plugins @acme/tooling/babel,tooling/babel --presets @acme/presets/react,custom/preset",
        )]);
        assert!(
            babel.packages.contains(&"@acme/tooling".to_string()),
            "{:?}",
            babel.packages
        );
        assert!(
            babel.packages.contains(&"tooling".to_string()),
            "{:?}",
            babel.packages
        );
        assert!(
            babel.packages.contains(&"@acme/presets".to_string()),
            "{:?}",
            babel.packages
        );
        assert!(
            babel.packages.contains(&"custom".to_string()),
            "{:?}",
            babel.packages
        );
        assert!(
            !babel
                .packages
                .contains(&"@acme/babel-plugin-tooling".to_string()),
            "{:?}",
            babel.packages
        );
        assert!(
            !babel.packages.contains(&"babel-plugin-tooling".to_string()),
            "{:?}",
            babel.packages
        );

        // `extract_script_uses_with_own_scripts` skips `pnpm <pkg-script>`.
        let vercel = vec![(
            "buildCommand".to_string(),
            "pnpm eslint && vite build".to_string(),
        )];
        let vu = extract_script_uses_with_own_scripts(&vercel, ["eslint"]);
        assert!(!vu.bins.contains(&"eslint".to_string()), "{:?}", vu.bins);
        assert!(vu.bins.contains(&"vite".to_string()), "{:?}", vu.bins);

        // Newer pnpm subcommands, bun lint, cd && chains, and macOS/POSIX global binaries.
        let extra = uses(&[
            (
                "release",
                "pnpm change && pnpm deprecate && pnpm dist-tag ls && pnpm undeprecate",
            ),
            (
                "lint",
                "bun lint && chflags hidden out && file out && xattr -c out",
            ),
            ("sub", "cd packages/app && vitest run"),
            ("explicit", "./node_modules/.bin/file src/index.ts"),
        ]);
        assert_eq!(extra.bins, ["file", "vitest"]);

        // Windows `.cmd`/`.exe` suffixes, backslash `node_modules\.bin\` paths, and delete commands
        // must credit the real binary without crediting deleted `node_modules/.bin/*` targets.
        let win_and_rm = uses(&[
            ("a", r"node_modules\.bin\vite.cmd build && tsc.cmd --noEmit"),
            ("b", r"..\node_modules\.bin\eslint.CMD ."),
            (
                "c",
                "rm -rf node_modules/.bin/esbuild && unlink node_modules/.bin/rollup",
            ),
            ("d", "rimraf node_modules/.bin/terser dist"),
        ]);
        assert_eq!(win_and_rm.bins, ["eslint", "rimraf", "tsc", "vite"]);
        assert!(win_and_rm.packages.is_empty(), "{:?}", win_and_rm.packages);

        // POSIX leading escapes (`\eslint .`) still unescape to `eslint`, while Windows paths
        // remain paths, and multi-byte UTF-8 command names never panic in suffix stripping.
        let posix_and_unicode = uses(&[
            ("a", r"\eslint . && .\scripts\build.js"),
            ("b", "éabc --flag && é.cmd && 日本語.exe"),
        ]);
        assert_eq!(posix_and_unicode.bins, ["eslint", "é", "éabc", "日本語"]);

        // POSIX arithmetic expansion `$((...))` must not be parsed as command substitution.
        let arith = uses(&[
            (
                "a",
                "N=$((COUNT + 1)) && echo $((1 + (2 * 3))) && echo \"$((FOO + BAR))\"",
            ),
            ("b", "vite --port $((3000 + OFFSET))"),
        ]);
        assert_eq!(arith.bins, ["vite"]);

        // CRLF line continuations, Jest CLI flags, wrapper runners, implicit tool deps, and
        // macOS system utilities.
        let extended = uses(&[
            ("crlf", "vite \\\r\n  build && echo \"hello\\\r\nworld\""),
            (
                "jest",
                "jest --env jsdom --reporters default,jest-junit --setupFiles fake-indexeddb/auto --setupFilesAfterEnv @testing-library/jest-dom --testResultsProcessor jest-sonar-reporter",
            ),
            (
                "wrappers",
                "percy exec -- vitest run && bumpp --execute \"tsx scripts/post.ts\" && tsc-watch --onSuccess \"esbuild src/index.ts\" && pm2 start app.js --interpreter tsx",
            ),
            ("implicit", "nuxt typecheck && astro check"),
            (
                "macos",
                "sips -z 64 64 a.png && iconutil -c icns a.iconset && spctl -a app && hdiutil info && lipo -info bin",
            ),
        ]);
        assert_eq!(
            extended.bins,
            [
                "astro",
                "bumpp",
                "esbuild",
                "jest",
                "nuxt",
                "percy",
                "pm2",
                "tsc-watch",
                "tsx",
                "vite",
                "vitest"
            ]
        );
        assert_eq!(
            extended.packages,
            [
                "@astrojs/check",
                "@testing-library/jest-dom",
                "fake-indexeddb",
                "jest-environment-jsdom",
                "jest-junit",
                "jest-sonar-reporter",
                "vue-tsc"
            ]
        );
    }
}

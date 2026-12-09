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
    let own_scripts: FxHashSet<&str> = scripts.iter().map(|(k, _)| k.as_str()).collect();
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

        // Handle `./node_modules/.bin/<cmd>` or `node_modules/.bin/<cmd>`.
        let cmd = if let Some(bin) = strip_node_modules_bin(raw_cmd) {
            bin
        } else if raw_cmd.ends_with("/env") {
            "env"
        } else if raw_cmd.contains('/') || raw_cmd.contains('\\') {
            // Local script path or absolute binary path, not an npm package binary.
            return;
        } else {
            raw_cmd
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
            "nodemon" | "chokidar" | "onchange" | "wait-on" | "watch" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_watcher(rest, depth);
            }
            "c8" | "nyc" => {
                self.bins.insert(cmd.to_string());
                self.unwrap_coverage(rest, depth);
            }
            "mocha" => {
                self.bins.insert(cmd.to_string());
                self.extract_preload_flags(rest);
            }
            _ if is_builtin_or_system(cmd) => {}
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
        self.analyze_command(&args[i..], depth + 1);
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
        self.analyze_command(&args[i..], depth + 1);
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
            if matches!(args[i].as_str(), "--cwd" | "-c" | "--config") {
                i += 2;
            } else {
                i += 1;
            }
        }
        if let Some(sub) = args.get(i).map(String::as_str)
            && matches!(sub, "x" | "exec")
        {
            self.unwrap_exec(&args[i + 1..], depth);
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
                "-r" | "--require" | "--import" | "--loader" | "--experimental-loader"
            ) {
                if let Some(val) = args.get(i + 1)
                    && let Some(pkg) = extract_bare_package(val)
                {
                    self.packages.insert(pkg);
                }
                i += 2;
                continue;
            }
            for prefix in [
                "--require=",
                "-r=",
                "--import=",
                "--loader=",
                "--experimental-loader=",
            ] {
                if let Some(val) = a.strip_prefix(prefix)
                    && let Some(pkg) = extract_bare_package(val)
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
                    }
                    if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'(') {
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
                    let ch = input[i..].chars().next().unwrap();
                    token.push(ch);
                    i += ch.len_utf8();
                }
                if i < len {
                    i += 1;
                }
            }
            b'\\' => {
                if i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        i += 2;
                    } else {
                        has_token = true;
                        let ch = input[i + 1..].chars().next().unwrap();
                        token.push(ch);
                        i += 1 + ch.len_utf8();
                    }
                } else {
                    i += 1;
                }
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                has_token = true;
                let (inner, end) = scan_cmd_subst(input, i + 2);
                ctx.parse_script(inner, depth + 1);
                token.push_str(&input[i..end]);
                i = end;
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
                let ch = input[i..].chars().next().unwrap();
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

fn strip_node_modules_bin(cmd: &str) -> Option<&str> {
    let rest = cmd
        .strip_prefix("./node_modules/.bin/")
        .or_else(|| cmd.strip_prefix("node_modules/.bin/"))?;
    (!rest.is_empty() && !rest.contains('/')).then_some(rest)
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

/// Extract bare npm package name from a module specifier (`dotenv/config` -> `dotenv`,
/// `@swc-node/register/esm` -> `@swc-node/register`).
fn extract_bare_package(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() || spec.starts_with(['.', '/', '~', '$', '-']) || spec.contains(':') {
        return None;
    }
    if let Some(rest) = spec.strip_prefix('@') {
        let (scope, after) = rest.split_once('/')?;
        let pkg = after.split('/').next().unwrap_or(after);
        if scope.is_empty() || pkg.is_empty() {
            return None;
        }
        Some(format!("@{scope}/{pkg}"))
    } else {
        let pkg = spec.split('/').next().unwrap_or(spec);
        (!pkg.is_empty()).then(|| pkg.to_string())
    }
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
}

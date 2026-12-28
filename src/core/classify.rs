use super::config::{Class, Config};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Verdict {
    pub class: Class,
    pub expected_mb: u64,
    pub cap_mb: u64,
}

const LIGHT: &[&str] = &[
    "git",
    "ls",
    "grep",
    "rg",
    "cat",
    "head",
    "tail",
    "echo",
    "cd",
    "pwd",
    "find",
    "sed",
    "jq",
    "cargo fmt",
];
const MEDIUM: &[&str] = &[
    "tsc",
    "eslint",
    "vitest",
    "jest",
    "pytest",
    "rsbuild",
    "rsbuild-node",
];
const HEAVY: &[&str] = &[
    "gradle",
    "gradlew",
    "java",
    "playwright",
    "vite",
    "webpack",
    "cargo",
    "docker run",
    "docker build",
    "docker compose up",
];
const WRAPPERS: &[&str] = &[
    "rtk", "sudo", "time", "nice", "nohup", "env", "command", "npx", "timeout",
];
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash"];

/// `*` matches any text, everything else matches itself.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some((star_p, star_t)) = star {
            star = Some((star_p, star_t + 1));
            pi = star_p + 1;
            ti = star_t + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

fn segments(command: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quote, mut escaped) = (0, None, false);
    for (i, c) in command.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote.is_some() {
            if quote == Some(c) {
                quote = None;
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if matches!(c, ';' | '|' | '&' | '\n') {
            out.push(&command[start..i]);
            start = i + 1;
        }
    }
    out.push(&command[start..]);
    out
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn without_wrappers(segment: &str) -> Vec<&str> {
    let mut words: &[&str] = &segment.split_whitespace().collect::<Vec<_>>();
    loop {
        match words {
            [first, rest @ ..] if is_assignment(first) => words = rest,
            ["pnpm", "exec", rest @ ..] => words = rest,
            [first, rest @ ..] if WRAPPERS.contains(first) => {
                words = rest;
                // options of the wrapper and their numbers, as in `nice -n 10` or `timeout 60s`
                while let [option, rest @ ..] = words
                    && option.starts_with(|c: char| c == '-' || c.is_ascii_digit())
                {
                    words = rest;
                }
            }
            _ => return words.to_vec(),
        }
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn verdict(cfg: &Config, class: Class, expected: Option<u64>, cap: Option<u64>) -> Verdict {
    let (expected_mb, cap_mb) = match class {
        Class::Light | Class::Unknown => (0, cfg.heavy.cap_mb),
        Class::Medium => (
            expected.unwrap_or(cfg.medium.expected_mb),
            cap.unwrap_or(cfg.medium.cap_mb),
        ),
        Class::Heavy => (
            expected.unwrap_or(cfg.heavy.expected_mb),
            cap.unwrap_or(cfg.heavy.cap_mb),
        ),
    };
    Verdict {
        class,
        expected_mb,
        cap_mb,
    }
}

fn user_rule(cfg: &Config, texts: &[&str]) -> Option<Verdict> {
    cfg.commands
        .iter()
        .find(|rule| texts.iter().any(|text| glob_match(&rule.pattern, text)))
        .map(|rule| verdict(cfg, rule.class, rule.expected_mb, rule.cap_mb))
}

fn classify_text(cfg: &Config, texts: &[&str]) -> Verdict {
    if let Some(found) = user_rule(cfg, texts) {
        return found;
    }
    let is = |name: &&str| {
        texts.iter().any(|text| {
            text.strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        })
    };
    // light first: "cargo fmt" is an exception to "cargo"
    let class = if LIGHT.iter().any(&is) {
        Class::Light
    } else if HEAVY.iter().any(&is) {
        Class::Heavy
    } else if MEDIUM.iter().any(is) {
        Class::Medium
    } else {
        Class::Unknown
    };
    verdict(cfg, class, None, None)
}

fn heaviest_segment<'a>(cfg: &Config, command: &'a str) -> (Verdict, Vec<&'a str>) {
    let mut heaviest = (verdict(cfg, Class::Light, None, None), Vec::new());
    for segment in segments(command) {
        let words = without_wrappers(segment);
        let Some(program) = words.first() else {
            continue;
        };
        let stripped = words.join(" ");
        let reduced = format!("{}{}", file_name(program), &stripped[program.len()..]);
        let found = classify_text(cfg, &[segment.trim(), &stripped, &reduced]);
        if found.class > heaviest.0.class || heaviest.1.is_empty() {
            heaviest = (found, words);
        }
    }
    heaviest
}

pub fn classify_command(cfg: &Config, command: &str) -> Verdict {
    heaviest_segment(cfg, command).0
}

/// Short name of a command for the log.
pub fn command_label(cfg: &Config, command: &str) -> String {
    label(&heaviest_segment(cfg, command).1)
}

pub const GRADLE_DAEMON: &str = "Gradle daemon";
/// The small `gradlew` process that waits while a daemon does the build.
pub const GRADLE_STARTER: &str = "Gradle starter";

/// Program name and first argument, without parts that can hold secrets.
pub fn label<S: AsRef<str>>(argv: &[S]) -> String {
    let program = argv.first().map_or("", |p| file_name(p.as_ref()));
    if program == "java" {
        let has = |end: &str| argv.iter().any(|a| a.as_ref().ends_with(end));
        if has(".GradleDaemon") {
            return GRADLE_DAEMON.to_string();
        }
        if has("gradle-wrapper.jar") {
            return GRADLE_STARTER.to_string();
        }
    }
    let argument = argv.get(1).map_or("", |a| a.as_ref());
    let argument = argument.split('=').next().unwrap_or("");
    let short_option = argument.starts_with('-') && !argument.starts_with("--");
    if argument.is_empty() || short_option || argument.contains("://") {
        program.to_string()
    } else {
        format!("{program} {argument}")
    }
}

pub fn classify_process(cfg: &Config, argv: &[String]) -> Verdict {
    let unknown = verdict(cfg, Class::Unknown, None, None);
    let Some(program) = argv.first().map(|p| file_name(p)) else {
        return unknown;
    };
    if SHELLS.contains(&program) {
        // only user rules can name a script, `sh -c <text>` is never matched
        return match argv.get(1) {
            Some(script) if !script.starts_with('-') => {
                user_rule(cfg, &[&argv[1..].join(" ")]).unwrap_or(unknown)
            }
            _ => unknown,
        };
    }
    let (mut name, mut args) = (program, &argv[1..]);
    if matches!(program, "node" | "python3")
        && let Some(script) = args.iter().position(|a| !a.starts_with('-'))
    {
        name = file_name(&args[script]);
        for extension in [".js", ".mjs", ".cjs", ".py"] {
            name = name.strip_suffix(extension).unwrap_or(name);
        }
        args = &args[script + 1..];
    }
    let full = argv.join(" ");
    if full.contains("playwright") && full.contains("/cli.js") {
        name = "playwright";
    }
    let reduced = std::iter::once(name)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    classify_text(cfg, &[&full, &reduced])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(command: &str) -> Class {
        classify_command(&Config::default(), command).class
    }

    fn process(argv: &[&str]) -> Class {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        classify_process(&Config::default(), &argv).class
    }

    #[test]
    fn globs() {
        assert!(glob_match(
            "*vitest*--coverage*",
            "npx vitest run --coverage"
        ));
        assert!(glob_match("a*b*c", "a-b-b-c"));
        assert!(glob_match("*", ""));
        assert!(glob_match("gradle", "gradle"));
        assert!(!glob_match("gradle", "gradlew"));
        assert!(!glob_match("a*b", "a-b-c"));
        assert!(!glob_match("", "x"));
    }

    #[test]
    fn simple_commands() {
        assert_eq!(class("git status"), Class::Light);
        assert_eq!(class("tsc -p ."), Class::Medium);
        assert_eq!(class("./foo.sh"), Class::Unknown);
        let build = classify_command(&Config::default(), "./gradlew build");
        assert_eq!(build.class, Class::Heavy);
        assert_eq!((build.expected_mb, build.cap_mb), (6144, 10240));
        assert_eq!(class("docker compose up -d"), Class::Heavy);
        assert_eq!(class("docker ps"), Class::Unknown);
    }

    #[test]
    fn highest_class_wins() {
        assert_eq!(
            class("cd app && FOO=1 rtk ./gradlew build | tail -5"),
            Class::Heavy
        );
        assert_eq!(class("ls; tsc"), Class::Medium);
        assert_eq!(class("ls\ncargo build"), Class::Heavy);
        assert_eq!(class("tsc 2>&1 | tail"), Class::Medium);
    }

    #[test]
    fn quotes_are_not_separators() {
        assert_eq!(class(r#"git commit -m "fix; cargo build""#), Class::Light);
        assert_eq!(class("git commit -m 'a && cargo build'"), Class::Light);
        assert_eq!(class(r#"echo "a \" ; cargo b""#), Class::Light);
        assert_eq!(class(r"echo a\; cargo"), Class::Light);
    }

    #[test]
    fn wrappers_are_skipped() {
        assert_eq!(class("timeout 60 pnpm exec playwright test"), Class::Heavy);
        assert_eq!(class("nice -n 10 cargo test"), Class::Heavy);
        assert_eq!(class("npx --yes vitest run"), Class::Medium);
    }

    #[test]
    fn user_rule_first() {
        let cfg = Config::parse(
            "[[commands]]\nmatch = \"*vitest*--coverage*\"\nclass = \"heavy\"\n\
             [[commands]]\nmatch = \"./scripts/import-data.sh*\"\nclass = \"heavy\"\nexpected_gb = 5\n\
             [[commands]]\nmatch = \"cargo fmt*\"\nclass = \"light\"",
        )
        .unwrap();
        assert_eq!(
            classify_command(&cfg, "npx vitest run --coverage").class,
            Class::Heavy
        );
        assert_eq!(
            classify_command(&cfg, "npx vitest run").class,
            Class::Medium
        );
        let import = classify_command(&cfg, "./scripts/import-data.sh x");
        assert_eq!((import.class, import.expected_mb), (Class::Heavy, 5120));
        let fmt = classify_command(&cfg, "cargo fmt");
        assert_eq!((fmt.class, fmt.expected_mb), (Class::Light, 0));
    }

    #[test]
    fn labels_leave_out_secrets() {
        let cfg = Config::default();
        assert_eq!(command_label(&cfg, r#"curl -H "Authorization: x""#), "curl");
        assert_eq!(
            command_label(&cfg, "TOKEN=abc ./run.sh --key=abc"),
            "run.sh --key"
        );
        assert_eq!(command_label(&cfg, "curl https://me:pw@host/"), "curl");
        assert_eq!(
            command_label(&cfg, "cd app && ./gradlew build -x"),
            "gradlew build"
        );
    }

    #[test]
    fn gradle_processes_have_names() {
        let daemon = [
            "/jdk/bin/java",
            "-Xmx2g",
            "org.gradle.launcher.daemon.bootstrap.GradleDaemon",
        ];
        assert_eq!(label(&daemon), "Gradle daemon");
        let starter = [
            "java",
            "-Xmx64m",
            "-jar",
            "/a/gradle/wrapper/gradle-wrapper.jar",
            "build",
        ];
        assert_eq!(label(&starter), "Gradle starter");
        assert_eq!(
            label(&["vim", "gradle-wrapper.jar"]),
            "vim gradle-wrapper.jar"
        );
    }

    #[test]
    fn cargo_fmt_is_light() {
        let cfg = Config::default();
        let class = |command: &str| classify_command(&cfg, command).class;
        assert_eq!(class("cargo fmt --check"), Class::Light);
        assert_eq!(class("cargo fmt && cargo build"), Class::Heavy);
        assert_eq!(class("cargo fmtx"), Class::Heavy);
        let argv = ["/home/me/.cargo/bin/cargo", "fmt"].map(String::from);
        assert_eq!(classify_process(&cfg, &argv).class, Class::Light);
    }

    #[test]
    fn short_options_are_not_logged() {
        assert_eq!(label(&["mysql", "-pS3cret"]), "mysql");
        assert_eq!(label(&["tool", "--quiet"]), "tool --quiet");
    }

    #[test]
    fn user_rules_apply_to_shell_scripts() {
        let cfg = Config::parse(
            "[[commands]]\nmatch = \"./scripts/import-data.sh*\"\nclass = \"heavy\"\ncap_gb = 3\n\
             [[commands]]\nmatch = \"*cargo*\"\nclass = \"heavy\"",
        )
        .unwrap();
        let class = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            classify_process(&cfg, &argv)
        };
        let import = class(&["/bin/bash", "./scripts/import-data.sh", "x"]);
        assert_eq!((import.class, import.cap_mb), (Class::Heavy, 3072));
        assert_eq!(class(&["zsh", "-c", "cargo build"]).class, Class::Unknown);
        assert_eq!(class(&["bash", "./gradlew", "build"]).class, Class::Unknown);
    }

    #[test]
    fn processes() {
        assert_eq!(
            process(&["node", "/x/node_modules/vitest/vitest.mjs", "run"]),
            Class::Medium
        );
        assert_eq!(
            process(&["node", "--max-old-space-size=4096", "/x/bin/tsc", "-p", "."]),
            Class::Medium
        );
        assert_eq!(
            process(&["/opt/jdk/bin/java", "-jar", "a.jar"]),
            Class::Heavy
        );
        assert_eq!(process(&["zsh", "-c", "./gradlew build"]), Class::Unknown);
        assert_eq!(
            process(&["node", "/x/node_modules/@playwright/test/cli.js", "test"]),
            Class::Heavy
        );
        assert_eq!(process(&["rsbuild-node"]), Class::Medium);
        assert_eq!(process(&["node"]), Class::Unknown);
        assert_eq!(process(&[]), Class::Unknown);
    }

    #[test]
    fn odd_input_does_not_panic() {
        for text in ["", "\"", "a \\", "&&;;", "é \"ü\\", "sudo", "A=1"] {
            class(text);
        }
        assert_eq!(class(""), Class::Light);
        class(&"a;\"".repeat(350_000));
        assert!(!glob_match("*a*a*a*b", &"a".repeat(100_000)));
    }
}

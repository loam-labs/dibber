//! The egress allowlist, opt-in with `[egress] enabled = true`.
//!
//! With Docker and a dev container, a ticket's network is made `--internal`
//! (no route out). One sidecar per ticket, from the `dibber-egress` crate in
//! this repo, joins that network and the default bridge. The toolchain
//! containers get `HTTP(S)_PROXY` pointing at it, so they reach the package
//! registries found from the project's manifests, plus `[egress] allow`, and
//! nothing else. The proxy prints `blocked: <host>` for each refusal;
//! `Toolchain` appends those lines to a command's output, so the coder sees
//! them. Web tools run in Dibber on the host and are not affected.
//!
//! No image is published: Dibber embeds the crate's Dockerfile and source and
//! runs `docker build`, tagged with a hash of them (like the toolchain image).
//!
//! This file is the pure part (lists, argument lists, parsing) plus the build.

use anyhow::{Context, Result};

use crate::devcontainer::image_tag;
use crate::services::docker_cli;

const DOCKERFILE: &str = include_str!("../../dibber-egress/Dockerfile");
const CARGO_TOML: &str = include_str!("../../dibber-egress/Cargo.toml");
const MAIN_RS: &str = include_str!("../../dibber-egress/src/main.rs");

/// The proxy's port inside the sidecar.
pub const PORT: u16 = 3128;

/// Manifest file -> the registries its package manager talks to.
const REGISTRIES: &[(&str, &[&str])] = &[
    ("package.json", &["registry.npmjs.org"]),
    ("requirements.txt", &["pypi.org", "files.pythonhosted.org"]),
    ("pyproject.toml", &["pypi.org", "files.pythonhosted.org"]),
    ("Cargo.toml", &["crates.io", "static.crates.io", "index.crates.io"]),
    ("go.mod", &["proxy.golang.org", "sum.golang.org"]),
    ("Gemfile", &["rubygems.org"]),
    ("pom.xml", &["repo.maven.apache.org"]),
    ("build.gradle", &["repo.maven.apache.org"]),
    ("build.gradle.kts", &["repo.maven.apache.org"]),
];

/// Registry defaults for the manifests in `root`, then `extra`, without repeats.
pub fn allowlist(root: &std::path::Path, extra: &[String]) -> Vec<String> {
    let found = REGISTRIES.iter().filter(|(file, _)| root.join(file).is_file()).flat_map(|(_, hosts)| hosts.iter());
    let mut out: Vec<String> = vec![];
    for host in found.map(|h| h.to_string()).chain(extra.iter().map(|h| h.trim().to_string())) {
        if !host.is_empty() && !out.contains(&host) {
            out.push(host);
        }
    }
    out
}

/// The sidecar's name: its ticket network's, with `-egress` for `-net`.
pub fn sidecar_name(network: &str) -> String {
    format!("{}-egress", network.trim_end_matches("-net"))
}

/// The tag of the locally built image: a hash of everything it is built from.
pub fn image() -> String {
    image_tag("egress", &[DOCKERFILE, CARGO_TOML, MAIN_RS]).replacen("dibber-dev/", "dibber-egress/", 1)
}

/// Make the image exist (built on first use, from the embedded sources).
pub fn ensure_image() -> Result<String> {
    let tag = image();
    if docker_cli(&["image", "inspect", "--format", "{{.Id}}", &tag], false).is_ok() {
        return Ok(tag);
    }
    let dir = std::env::temp_dir().join(format!("dibber-egress-build-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(dir.join("Dockerfile"), DOCKERFILE)?;
    std::fs::write(dir.join("Cargo.toml"), CARGO_TOML)?;
    std::fs::write(dir.join("src/main.rs"), MAIN_RS)?;
    let built = docker_cli(&["build", "--label", "dibber.role=egress", "-t", &tag, &dir.display().to_string()], true);
    let _ = std::fs::remove_dir_all(&dir);
    built.context("building the egress proxy image")?;
    Ok(tag)
}

/// `docker run` for the sidecar. It starts on the default bridge (its way
/// out); `network_connect_args` then puts it on the ticket's internal network.
pub fn run_args(
    name: &str,
    image: &str,
    project: &str,
    owner: &str,
    hosts: &[String],
    forwards: &[Forward],
) -> Vec<String> {
    let mut a: Vec<String> = ["run", "-d", "--init", "--name", name, "--cap-drop", "ALL", "--read-only"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.extend(["--security-opt".into(), "no-new-privileges".into()]);
    for (k, v) in [
        ("dibber.project", project),
        ("dibber.ticket", owner),
        ("dibber.role", "egress"),
        (ALLOW_LABEL, &hosts.join(",")),
        (FORWARDS_LABEL, &forwards.iter().map(Forward::spec).collect::<Vec<_>>().join(",")),
    ] {
        a.push("--label".into());
        a.push(format!("{k}={v}"));
    }
    for f in forwards {
        a.push("-p".into());
        a.push(format!("127.0.0.1:{0}:{0}", f.host_port));
    }
    a.push(image.to_string());
    for f in forwards {
        a.push("--forward".into());
        a.push(f.spec());
    }
    a.extend(hosts.iter().cloned());
    a
}

/// A host port the sidecar publishes and forwards to a container's port on
/// the internal network, so app servers stay reachable on `127.0.0.1:<port>`.
#[derive(Clone, Debug, PartialEq)]
pub struct Forward {
    pub host_port: u16,
    pub container: String,
    pub port: u16,
}

impl Forward {
    /// `--forward` syntax of dibber-egress: `<hostport>:<container>:<port>`.
    pub fn spec(&self) -> String {
        format!("{}:{}:{}", self.host_port, self.container, self.port)
    }
}

/// The forwards in a label value (`spec,spec`).
pub fn parse_forwards(label: &str) -> Vec<Forward> {
    label
        .split(',')
        .filter_map(|s| {
            let mut p = s.splitn(3, ':');
            Some(Forward {
                host_port: p.next()?.parse().ok()?,
                container: p.next()?.to_string(),
                port: p.next()?.parse().ok()?,
            })
        })
        .collect()
}

/// `old` plus the entries of `new` whose host port isn't in it.
pub fn merge_forwards(mut old: Vec<Forward>, new: &[Forward]) -> Vec<Forward> {
    for f in new {
        if !old.iter().any(|o| o.host_port == f.host_port) {
            old.push(f.clone());
        }
    }
    old
}

/// The label a sidecar records its forwards in.
pub const FORWARDS_LABEL: &str = "dibber.forwards";

/// The label a sidecar records its allowlist in, so a changed list restarts it.
pub const ALLOW_LABEL: &str = "dibber.egress";

/// Join the ticket's internal network; `name` resolves to the sidecar there.
pub fn network_connect_args(network: &str, sidecar: &str) -> Vec<String> {
    ["network", "connect", network, sidecar].iter().map(|s| s.to_string()).collect()
}

/// The environment that points tools at the proxy, upper and lower case.
/// `no_proxy`: names to reach directly (the ticket's service containers).
pub fn proxy_env(sidecar: &str, no_proxy: &[String]) -> Vec<(String, String)> {
    let url = format!("http://{sidecar}:{PORT}");
    let mut skip = vec!["localhost".to_string(), "127.0.0.1".into()];
    skip.extend(no_proxy.iter().cloned());
    let skip = skip.join(",");
    let mut out = vec![];
    for (name, value) in [("HTTP_PROXY", &url), ("HTTPS_PROXY", &url), ("NO_PROXY", &skip)] {
        out.push((name.to_string(), value.clone()));
        out.push((name.to_lowercase(), value.clone()));
    }
    out
}

/// The hosts named by `blocked: <host>` lines in the sidecar's output, in order, once each.
pub fn blocked_hosts(logs: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for host in logs.lines().filter_map(|l| l.trim().strip_prefix("blocked: ")) {
        let host = host.trim().to_string();
        if !host.is_empty() && !out.contains(&host) {
            out.push(host);
        }
    }
    out
}

/// What the coder is told after a command, for hosts blocked since the last one.
pub fn blocked_note(hosts: &[String]) -> String {
    format!(
        "network: the egress allowlist blocked {}. Containers here can reach only package registries and the \
         project's `[egress] allow` hosts; if the task needs one of these, say so and ask for it.",
        hosts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dibber-egress-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_allowlist_comes_from_manifests_plus_the_project_extras() {
        let d = dir("allow");
        assert!(allowlist(&d, &[]).is_empty());
        std::fs::write(d.join("package.json"), "{}").unwrap();
        std::fs::write(d.join("pyproject.toml"), "").unwrap();
        std::fs::write(d.join("requirements.txt"), "").unwrap();
        std::fs::write(d.join("go.mod"), "").unwrap();
        let got = allowlist(&d, &["example.com".into(), " *.corp.dev ".into(), "pypi.org".into(), "".into()]);
        assert_eq!(
            got,
            [
                "registry.npmjs.org",
                "pypi.org",
                "files.pythonhosted.org",
                "proxy.golang.org",
                "sum.golang.org",
                "example.com",
                "*.corp.dev"
            ]
        );
        std::fs::write(d.join("Cargo.toml"), "").unwrap();
        std::fs::write(d.join("pom.xml"), "").unwrap();
        let got = allowlist(&d, &[]);
        assert!(got.contains(&"static.crates.io".to_string()) && got.contains(&"repo.maven.apache.org".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_sidecar_runs_with_its_allowlist_and_nothing_else() {
        assert_eq!(sidecar_name("dibber-app-t-1-net"), "dibber-app-t-1-egress");
        let a = run_args(
            "dibber-app-t-1-egress",
            "dibber-egress/egress:abc",
            "app",
            "T-1",
            &["a.io".into(), "*.b.io".into()],
            &[Forward { host_port: 4001, container: "dibber-app-t-1-dev".into(), port: 4001 }],
        );
        let line = a.join(" ");
        assert!(line.starts_with("run -d --init --name dibber-app-t-1-egress --cap-drop ALL --read-only"), "{line}");
        assert!(line.contains("--label dibber.project=app --label dibber.ticket=T-1 --label dibber.role=egress"));
        assert!(line.contains("--label dibber.egress=a.io,*.b.io"));
        assert!(
            line.ends_with("dibber-egress/egress:abc --forward 4001:dibber-app-t-1-dev:4001 a.io *.b.io"),
            "{line}"
        );
        assert!(line.contains(" -p 127.0.0.1:4001:4001 "), "{line}");
        assert!(!line.contains("--network") && !line.contains("--mount"));
        assert_eq!(network_connect_args("n", "s"), ["network", "connect", "n", "s"]);
        assert!(image().starts_with("dibber-egress/egress:"));
    }

    #[test]
    fn forwards_round_trip_and_merge_by_host_port() {
        let a = Forward { host_port: 4001, container: "c1".into(), port: 4001 };
        let b = Forward { host_port: 4002, container: "c2".into(), port: 80 };
        let label = [a.clone(), b.clone()].iter().map(Forward::spec).collect::<Vec<_>>().join(",");
        assert_eq!(parse_forwards(&label), [a.clone(), b.clone()]);
        assert!(parse_forwards("").is_empty() && parse_forwards("junk").is_empty());
        let other = Forward { host_port: 4001, container: "zz".into(), port: 1 };
        assert_eq!(merge_forwards(vec![a.clone()], &[other, b.clone()]), [a, b]);
    }

    #[test]
    fn tools_are_pointed_at_the_proxy_in_both_cases() {
        let env = proxy_env("dibber-app-t-1-egress", &["dibber-app-t-1-db".into()]);
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("HTTPS_PROXY"), Some("http://dibber-app-t-1-egress:3128"));
        assert_eq!(get("http_proxy"), get("HTTP_PROXY"));
        assert_eq!(get("no_proxy"), Some("localhost,127.0.0.1,dibber-app-t-1-db"));
    }

    #[test]
    fn blocked_lines_are_found_once_each() {
        let logs = "dibber-egress: 0.0.0.0:3128, allowing 3 hosts\nblocked: example.com\nblocked: evil.io\nblocked: example.com\n";
        assert_eq!(blocked_hosts(logs), ["example.com", "evil.io"]);
        assert!(blocked_hosts("nothing").is_empty());
        assert!(blocked_note(&["x.io".into()]).contains("blocked x.io"));
    }

    /// Real Docker: `DIBBER_DOCKER_TESTS=1 cargo test -p dibber-core -- --ignored egress`.
    /// Builds the sidecar image (a few minutes the first time).
    #[test]
    #[ignore]
    fn an_allowed_host_is_reachable_and_another_is_blocked() {
        if std::env::var("DIBBER_DOCKER_TESTS").is_err() {
            return;
        }
        use crate::toolchain::{Plan, exec_id};
        let repo = std::env::temp_dir().join(format!("dibber-egress-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join(".devcontainer.json"), r#"{"image": "alpine:3.21"}"#).unwrap();
        let plan = Plan {
            repo: repo.clone(),
            project: "dibber-test".into(),
            owner: format!("e{}", std::process::id()),
            worktree: repo.clone(),
            egress: Some(vec!["example.com".into()]),
            volume: false,
        };
        let tc = crate::toolchain::up(&plan, &[], &std::sync::atomic::AtomicBool::new(false)).unwrap().unwrap();
        let run = |line: &str| {
            let out = tc.command(&exec_id(), line, &[]).output().unwrap();
            format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
        };
        let ok = run("wget -q -O - http://example.com/ | head -c 200; echo; echo done");
        assert!(ok.to_lowercase().contains("example domain"), "allowed host: {ok}");
        let no = run("wget -T 10 -q -O - http://example.org/ 2>&1; echo exit=$?");
        assert!(!no.to_lowercase().contains("example domain") && !no.contains("exit=0"), "blocked host: {no}");
        // Not through the proxy: no route out of an internal network.
        let direct = run("unset http_proxy HTTP_PROXY; wget -T 5 -q -O - http://example.com/ 2>&1; echo exit=$?");
        assert!(!direct.contains("exit=0"), "direct: {direct}");
        assert_eq!(tc.new_blocked(), ["example.org"]);

        // A server inside the container is reached on 127.0.0.1:<port> from here, through the sidecar.
        let port = tc.port().unwrap();
        let mut server = tc
            .command(
                &exec_id(),
                &format!("while true; do printf 'HTTP/1.0 200 OK\\r\\n\\r\\nforwarded\\n' | nc -l -p {port}; done"),
                &[],
            )
            .spawn()
            .unwrap();
        let mut body = String::new();
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                use std::io::{Read, Write};
                let _ = write!(s, "GET / HTTP/1.0\r\n\r\n");
                let _ = s.read_to_string(&mut body);
                if body.contains("forwarded") {
                    break;
                }
            }
        }
        let _ = server.kill();
        let _ = server.wait();
        assert!(body.contains("forwarded"), "through the forwarded port: {body:?}");
        crate::toolchain::down(&plan.project, &plan.owner);
        let _ = std::fs::remove_dir_all(&repo);
    }
}

//! Dev container features, the small safe subset.
//!
//! A feature is an OCI artifact: one layer of media type
//! `application/vnd.devcontainers.layer.v1+tar`, an uncompressed tar with
//! `devcontainer-feature.json` and `install.sh`. The spec installs each one as
//! its own image layer: run `install.sh` as root, with each option as an
//! upper-case environment variable (`env_name`), defaults filled in from the
//! feature's own metadata.
//!
//! What Dibber does (no Node tool, no async runtime):
//! - fetch from **ghcr.io only**, over the registry HTTP API with ureq
//!   (anonymous pull token, manifest, blob);
//! - write the tars next to a generated Dockerfile; `ADD x.tar dir/` makes
//!   Docker extract them, so there is no tar code beyond reading one file;
//! - one `RUN` per feature, in `installsAfter` order, then the project's
//!   user is restored.
//!
//! What it refuses, with the reason (rather than half-installing): other
//! registries, plain tarball URLs and local paths; `dependsOn`; features that
//! need `privileged`, `capAdd`, `securityOpt`, `init`, `mounts`, an
//! `entrypoint` or their own lifecycle commands; and features together with
//! Docker Compose. The manifest (against its pinned or reported digest) and the
//! layer blob (against the manifest's sha256) are verified; a mismatch refuses.

use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

const REGISTRY: &str = "ghcr.io";
const LAYER: &str = "application/vnd.devcontainers.layer.v1+tar";
/// A feature is a few scripts; anything bigger is not one.
const MAX_BYTES: u64 = 20 * 1024 * 1024;

/// `ghcr.io/devcontainers/features/node:1`.
#[derive(Clone, Debug, PartialEq)]
pub struct FeatureRef {
    /// `devcontainers/features/node`.
    pub repo: String,
    /// A tag (`1`, `latest`) or a digest (`sha256:...`).
    pub reference: String,
}

impl FeatureRef {
    pub fn parse(id: &str) -> Result<FeatureRef> {
        let Some(path) = id.strip_prefix("ghcr.io/") else {
            bail!(
                "dev container feature `{id}`: only features on ghcr.io are supported (not other registries, URLs or \
                 local paths); install it in a Dockerfile (`build.dockerfile`) instead"
            );
        };
        let (repo, reference) = match path.split_once('@') {
            Some((r, digest)) => (r, digest.to_string()),
            None => match path.rsplit_once(':').filter(|(_, tag)| !tag.contains('/')) {
                Some((r, tag)) => (r, tag.to_string()),
                None => (path, "latest".to_string()),
            },
        };
        let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:".contains(c));
        if !ok(repo) || !ok(&reference) || repo.contains("..") || !repo.contains('/') {
            bail!("dev container feature `{id}` isn't a valid registry reference");
        }
        Ok(FeatureRef { repo: repo.to_string(), reference })
    }

    /// `ghcr.io/devcontainers/features/node`: what `installsAfter` names.
    pub fn id(&self) -> String {
        format!("{REGISTRY}/{}", self.repo)
    }
}

/// An option name as the environment variable `install.sh` reads: characters
/// that aren't word characters become `_`, leading digits and underscores
/// collapse to one `_`, upper-case.
pub fn env_name(option: &str) -> String {
    let s: String = option.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    let trimmed = s.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
    let s = if trimmed.len() == s.len() { s } else { format!("_{trimmed}") };
    s.to_uppercase()
}

/// What Dibber needs from `devcontainer-feature.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    /// Option name to its default.
    pub defaults: BTreeMap<String, String>,
    pub container_env: BTreeMap<String, String>,
    pub installs_after: Vec<String>,
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Read the metadata, refusing what Dibber can't install faithfully.
pub fn parse_meta(id: &str, json: &Value) -> Result<Meta> {
    let o = json.as_object().with_context(|| format!("feature `{id}`: devcontainer-feature.json isn't an object"))?;
    let refuse = |what: &str| -> Result<()> {
        bail!("dev container feature `{id}` needs {what}, which Dibber doesn't support yet: use a Dockerfile instead")
    };
    let present = |k: &str| match o.get(k) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    for (key, what) in [
        ("dependsOn", "`dependsOn`"),
        ("privileged", "a privileged container"),
        ("init", "`init`"),
        ("capAdd", "`capAdd`"),
        ("securityOpt", "`securityOpt`"),
        ("mounts", "`mounts`"),
        ("entrypoint", "an `entrypoint`"),
        ("onCreateCommand", "its own lifecycle commands"),
        ("updateContentCommand", "its own lifecycle commands"),
        ("postCreateCommand", "its own lifecycle commands"),
        ("postStartCommand", "its own lifecycle commands"),
        ("postAttachCommand", "its own lifecycle commands"),
    ] {
        if present(key) {
            refuse(what)?;
        }
    }
    let mut meta = Meta::default();
    if let Some(opts) = o.get("options").and_then(Value::as_object) {
        for (name, spec) in opts {
            if let Some(d) = spec.get("default").and_then(scalar) {
                meta.defaults.insert(name.clone(), d);
            }
        }
    }
    if let Some(env) = o.get("containerEnv").and_then(Value::as_object) {
        for (k, v) in env {
            if let Some(v) = scalar(v) {
                meta.container_env.insert(k.clone(), v);
            }
        }
    }
    if let Some(a) = o.get("installsAfter").and_then(Value::as_array) {
        meta.installs_after = a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    }
    Ok(meta)
}

/// The options `install.sh` sees, as `(ENV_NAME, value)`: declared defaults,
/// then what devcontainer.json sets. A string value is the `version` option;
/// `true` or `{}` means all defaults.
pub fn options_env(meta: &Meta, user: &Value) -> Result<Vec<(String, String)>> {
    let mut all = meta.defaults.clone();
    match user {
        Value::String(v) => {
            all.insert("version".into(), v.clone());
        }
        Value::Object(o) => {
            for (k, v) in o {
                let v =
                    scalar(v).with_context(|| format!("feature option `{k}` must be text, a number or a boolean"))?;
                all.insert(k.clone(), v);
            }
        }
        _ => {}
    }
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in all {
        if v.contains('\n') || v.contains('\0') {
            bail!("feature option `{k}` can't contain a line break");
        }
        out.insert(env_name(&k), v);
    }
    Ok(out.into_iter().collect())
}

/// One file's bytes from an uncompressed tar (what a feature layer is).
pub fn tar_file(tar: &[u8], wanted: &str) -> Option<Vec<u8>> {
    let mut at = 0;
    while at + 512 <= tar.len() {
        let header = &tar[at..at + 512];
        if header.iter().all(|b| *b == 0) {
            return None;
        }
        let name_end = header[..100].iter().position(|b| *b == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&header[..name_end]).to_string();
        let size_text =
            String::from_utf8_lossy(&header[124..136]).trim_matches(|c: char| c == '\0' || c == ' ').to_string();
        let size = usize::from_str_radix(&size_text, 8).ok()?;
        let body = at + 512;
        if header[156] == b'0' || header[156] == 0 {
            let name = name.trim_start_matches("./");
            if name == wanted {
                return tar.get(body..body + size).map(<[u8]>::to_vec);
            }
        }
        at = body + size.div_ceil(512) * 512;
    }
    None
}

/// A feature fetched and understood.
#[derive(Clone, Debug)]
pub struct Resolved {
    pub reference: FeatureRef,
    pub meta: Meta,
    pub env: Vec<(String, String)>,
    pub tar: Vec<u8>,
}

fn get(http: &ureq::Agent, url: &str, token: Option<&str>, accept: &str) -> Result<ureq::Response> {
    let mut req = http.get(url).set("Accept", accept);
    if let Some(t) = token {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    req.call().with_context(|| format!("fetching {url}"))
}

fn read_capped(r: ureq::Response) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    r.into_reader().take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!("a feature larger than {} MB isn't one", MAX_BYTES / 1024 / 1024);
    }
    Ok(bytes)
}

/// Download the feature's tar from ghcr.io.
pub fn fetch(r: &FeatureRef) -> Result<Vec<u8>> {
    let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).build();
    let token_url = format!("https://{REGISTRY}/token?service={REGISTRY}&scope=repository:{}:pull", r.repo);
    let token: Value = get(&http, &token_url, None, "application/json")?.into_json()?;
    let token = token.get("token").and_then(Value::as_str).context("ghcr.io gave no pull token")?;
    let manifest_url = format!("https://{REGISTRY}/v2/{}/manifests/{}", r.repo, r.reference);
    let resp = get(&http, &manifest_url, Some(token), "application/vnd.oci.image.manifest.v1+json")?;
    // A digest reference pins the manifest; a tag is checked against the digest the registry reports.
    let pinned = r.reference.starts_with("sha256:").then(|| r.reference.clone());
    let reported = resp.header("Docker-Content-Digest").map(str::to_string);
    let manifest_bytes = read_capped(resp)?;
    for expected in [pinned, reported].into_iter().flatten() {
        verify(&manifest_bytes, &expected).context("the manifest")?;
    }
    let manifest: Value = serde_json::from_slice(&manifest_bytes).context("the manifest isn't JSON")?;
    let digest = layer_digest(&manifest)
        .with_context(|| format!("{} isn't a dev container feature (no {LAYER} layer)", r.id()))?;
    let blob_url = format!("https://{REGISTRY}/v2/{}/blobs/{digest}", r.repo);
    let blob = read_capped(get(&http, &blob_url, Some(token), "application/octet-stream")?)?;
    verify(&blob, &digest).context("the feature layer")?;
    Ok(blob)
}

/// The feature layer's digest from an OCI manifest.
fn layer_digest(manifest: &Value) -> Option<String> {
    manifest
        .get("layers")?
        .as_array()?
        .iter()
        .find(|l| l.get("mediaType").and_then(Value::as_str) == Some(LAYER))?
        .get("digest")?
        .as_str()
        .filter(|d| d.starts_with("sha256:") && d[7..].chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_string)
}

/// Refuse `bytes` unless their sha256 is `digest` (`sha256:<hex>`).
pub fn verify(bytes: &[u8], digest: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    let Some(want) = digest.strip_prefix("sha256:") else { bail!("unsupported digest `{digest}` (only sha256)") };
    let got: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    if !got.eq_ignore_ascii_case(want) {
        bail!("digest mismatch: expected sha256:{want}, got sha256:{got}; refusing it");
    }
    Ok(())
}

/// Fetch and read one feature; `user` is its value in devcontainer.json.
pub fn resolve(id: &str, user: &Value) -> Result<Resolved> {
    let reference = FeatureRef::parse(id)?;
    let tar = fetch(&reference)?;
    let meta_bytes = tar_file(&tar, "devcontainer-feature.json")
        .with_context(|| format!("feature `{id}` has no devcontainer-feature.json"))?;
    if tar_file(&tar, "install.sh").is_none() {
        bail!("feature `{id}` has no install.sh");
    }
    let json: Value = serde_json::from_str(&crate::devcontainer::strip_jsonc(&String::from_utf8_lossy(&meta_bytes)))
        .with_context(|| format!("feature `{id}`: devcontainer-feature.json isn't valid JSON"))?;
    let meta = parse_meta(id, &json)?;
    let env = options_env(&meta, user)?;
    Ok(Resolved { reference, meta, env, tar })
}

/// Install order: as written, except a feature waits for the ones its
/// `installsAfter` names that are also in the list. (A cycle keeps the rest
/// in written order.)
pub fn order(mut left: Vec<Resolved>) -> Vec<Resolved> {
    let mut done: Vec<Resolved> = vec![];
    while !left.is_empty() {
        let ready = left.iter().position(|f| {
            f.meta.installs_after.iter().all(|a| {
                let a = a.split([':', '@']).next().unwrap_or(a);
                !left.iter().any(|o| o.reference.id() == a && o.reference != f.reference)
            })
        });
        done.push(left.remove(ready.unwrap_or(0)));
    }
    done
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A Dockerfile `ENV` value. `$` is left for Docker to expand: features use `${PATH}`.
fn env_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Who the features install for (`_REMOTE_USER`, `_CONTAINER_USER`).
pub fn user_env(remote_user: Option<&str>, container_user: Option<&str>) -> Vec<(String, String)> {
    let container = container_user.filter(|u| !u.is_empty()).unwrap_or("root");
    let remote = remote_user.filter(|u| !u.is_empty()).unwrap_or(container);
    let home = |u: &str| if u == "root" { "/root".to_string() } else { format!("/home/{u}") };
    vec![
        ("_REMOTE_USER".into(), remote.into()),
        ("_REMOTE_USER_HOME".into(), home(remote)),
        ("_CONTAINER_USER".into(), container.into()),
        ("_CONTAINER_USER_HOME".into(), home(container)),
    ]
}

/// The tar's file name in the build context.
pub fn tar_name(index: usize) -> String {
    format!("feature{index}.tar")
}

/// The Dockerfile that layers `features` (already in install order) on `base`.
/// `restore_user` is the base image's own `USER`, put back at the end.
pub fn dockerfile(base: &str, features: &[Resolved], user: &[(String, String)], restore_user: &str) -> String {
    let mut d = format!("FROM {base}\nUSER root\n");
    for (i, f) in features.iter().enumerate() {
        let dir = format!("/tmp/dibber-feature-{i}");
        d.push_str(&format!("# {}:{}\n", f.reference.id(), f.reference.reference));
        for (k, v) in &f.meta.container_env {
            d.push_str(&format!("ENV {k}={}\n", env_quote(v)));
        }
        d.push_str(&format!("ADD {} {dir}/\n", tar_name(i)));
        let env: Vec<String> = f.env.iter().chain(user).map(|(k, v)| format!("{k}={}", sh_quote(v))).collect();
        d.push_str(&format!(
            "RUN cd {dir} && chmod +x install.sh && env {} ./install.sh && rm -rf {dir}\n",
            env.join(" ")
        ));
    }
    if !restore_user.is_empty() {
        d.push_str(&format!("USER {restore_user}\n"));
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut out = vec![];
        for (name, body) in files {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            let size = format!("{:011o}", body.len());
            h[124..135].copy_from_slice(size.as_bytes());
            h[156] = b'0';
            out.extend_from_slice(&h);
            out.extend_from_slice(body.as_bytes());
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    #[test]
    fn references_are_ghcr_only() {
        let r = FeatureRef::parse("ghcr.io/devcontainers/features/node:1").unwrap();
        assert_eq!((r.repo.as_str(), r.reference.as_str()), ("devcontainers/features/node", "1"));
        assert_eq!(r.id(), "ghcr.io/devcontainers/features/node");
        assert_eq!(FeatureRef::parse("ghcr.io/a/b/c").unwrap().reference, "latest");
        assert_eq!(FeatureRef::parse("ghcr.io/a/b/c@sha256:abc").unwrap().reference, "sha256:abc");
        for bad in ["mcr.microsoft.com/devcontainers/features/node:1", "./local", "https://x/y.tgz", "ghcr.io/../x"] {
            assert!(FeatureRef::parse(bad).is_err(), "{bad}");
        }
        let why = format!("{:#}", FeatureRef::parse("./local").unwrap_err());
        assert!(why.contains("ghcr.io") && why.contains("Dockerfile"), "{why}");
    }

    #[test]
    fn a_blob_must_match_its_digest() {
        // sha256("abc")
        let digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify(b"abc", digest).is_ok());
        let why = format!("{:#}", verify(b"abd", digest).unwrap_err());
        assert!(why.contains("digest mismatch") && why.contains("refusing"), "{why}");
        assert!(verify(b"abc", "md5:00").is_err());
        let m = serde_json::json!({"layers": [{"mediaType": LAYER, "digest": digest}]});
        assert_eq!(layer_digest(&m).as_deref(), Some(digest));
        let odd = serde_json::json!({"layers": [{"mediaType": LAYER, "digest": "sha256:zz/../x"}]});
        assert_eq!(layer_digest(&odd), None);
    }

    #[test]
    fn option_names_follow_the_spec() {
        assert_eq!(env_name("version"), "VERSION");
        assert_eq!(env_name("install-tools"), "INSTALL_TOOLS");
        assert_eq!(env_name("3d.mode"), "_D_MODE");
        assert_eq!(env_name("__x"), "_X");
    }

    #[test]
    fn options_start_from_defaults_and_a_string_is_the_version() {
        let meta = parse_meta(
            "f",
            &serde_json::json!({
                "options": {"version": {"type": "string", "default": "lts"}, "pip": {"type": "boolean", "default": true}},
                "containerEnv": {"NVM_DIR": "/usr/local/share/nvm"},
                "installsAfter": ["ghcr.io/devcontainers/features/common-utils"]
            }),
        )
        .unwrap();
        assert_eq!(
            options_env(&meta, &serde_json::json!({})).unwrap(),
            [("PIP".into(), "true".into()), ("VERSION".into(), "lts".into())]
        );
        assert_eq!(options_env(&meta, &serde_json::json!("20")).unwrap()[1], ("VERSION".into(), "20".into()));
        let set = options_env(&meta, &serde_json::json!({"pip": false})).unwrap();
        assert_eq!(set[0], ("PIP".into(), "false".into()));
        assert!(options_env(&meta, &serde_json::json!({"version": "a\nb"})).is_err());
        assert_eq!(meta.container_env["NVM_DIR"], "/usr/local/share/nvm");
    }

    #[test]
    fn what_a_feature_needs_beyond_an_install_script_is_refused() {
        for (json, word) in [
            (serde_json::json!({"dependsOn": {"ghcr.io/x/y:1": {}}}), "dependsOn"),
            (serde_json::json!({"privileged": true}), "privileged"),
            (serde_json::json!({"capAdd": ["SYS_PTRACE"]}), "capAdd"),
            (serde_json::json!({"entrypoint": "/x.sh"}), "entrypoint"),
            (serde_json::json!({"postCreateCommand": "x"}), "lifecycle"),
        ] {
            let why = format!("{:#}", parse_meta("ghcr.io/a/b", &json).unwrap_err());
            assert!(why.contains(word) && why.contains("ghcr.io/a/b"), "{why}");
        }
        assert!(parse_meta("f", &serde_json::json!({"privileged": false, "dependsOn": {}})).is_ok());
    }

    #[test]
    fn a_file_is_read_out_of_a_tar() {
        let tar =
            tar_of(&[("./install.sh", "#!/bin/sh\necho hi\n"), ("./devcontainer-feature.json", "{\"id\":\"x\"}")]);
        assert_eq!(tar_file(&tar, "devcontainer-feature.json").unwrap(), b"{\"id\":\"x\"}");
        assert_eq!(tar_file(&tar, "install.sh").unwrap(), b"#!/bin/sh\necho hi\n");
        assert_eq!(tar_file(&tar, "missing"), None);
    }

    fn resolved(repo: &str, after: &[&str], env: &[(&str, &str)]) -> Resolved {
        Resolved {
            reference: FeatureRef { repo: repo.into(), reference: "1".into() },
            meta: Meta { installs_after: after.iter().map(|s| s.to_string()).collect(), ..Meta::default() },
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            tar: vec![],
        }
    }

    #[test]
    fn install_order_honours_installs_after() {
        let a = resolved("x/features/node", &["ghcr.io/x/features/common-utils"], &[]);
        let b = resolved("x/features/common-utils", &[], &[]);
        let c = resolved("x/features/go", &["ghcr.io/x/features/not-listed:1"], &[]);
        let names: Vec<String> = order(vec![a, b, c]).iter().map(|f| f.reference.repo.clone()).collect();
        assert_eq!(names, ["x/features/common-utils", "x/features/node", "x/features/go"]);
        let x = resolved("x/a", &["ghcr.io/x/b"], &[]);
        let y = resolved("x/b", &["ghcr.io/x/a"], &[]);
        assert_eq!(order(vec![x, y]).len(), 2, "a cycle doesn't loop");
    }

    #[test]
    fn the_dockerfile_runs_each_install_as_root_with_quoted_options() {
        let mut f = resolved("devcontainers/features/node", &[], &[("VERSION", "it's 20")]);
        f.meta.container_env.insert("NVM_DIR".into(), "/opt/${PATH} \"nvm\"".into());
        let user = user_env(Some("node"), None);
        let d = dockerfile("node:22", &[f], &user, "node");
        assert!(d.starts_with("FROM node:22\nUSER root\n"), "{d}");
        assert!(d.contains("ENV NVM_DIR=\"/opt/${PATH} \\\"nvm\\\"\""), "{d}");
        assert!(d.contains("ADD feature0.tar /tmp/dibber-feature-0/"), "{d}");
        assert!(
            d.contains(
                "env VERSION='it'\\''s 20' _REMOTE_USER='node' _REMOTE_USER_HOME='/home/node' _CONTAINER_USER='root'"
            ),
            "{d}"
        );
        assert!(d.contains("./install.sh && rm -rf /tmp/dibber-feature-0"), "{d}");
        assert!(d.ends_with("USER node\n"), "{d}");
        assert!(!dockerfile("x", &[], &[], "").contains("USER x"));
    }
}

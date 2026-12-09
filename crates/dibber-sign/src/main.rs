//! Release signing for Dibber's updater (minisign format, the same crate the
//! app verifies with: `dibber_core::update`).
//!
//!   dibber-sign keygen <dir>   write <dir>/minisign.key and minisign.pub,
//!                              print the public key for `update::PUBLIC_KEY`
//!   dibber-sign sign <file>    write <file>.minisig, with the secret key
//!                              read from $MINISIGN_SECRET_KEY (the .key text)
//!
//! The secret key belongs in the release workflow's secret and a password
//! manager, never in the repo.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["keygen", dir] => keygen(dir),
        ["sign", file] => sign(file),
        _ => Err("usage: dibber-sign keygen <dir> | dibber-sign sign <file>".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn keygen(dir: &str) -> Result<()> {
    let dir = std::path::Path::new(dir);
    let key = dir.join("minisign.key");
    if key.exists() {
        return Err(format!("{} exists; not overwriting a signing key", key.display()).into());
    }
    std::fs::create_dir_all(dir)?;
    let kp = minisign::KeyPair::generate_unencrypted_keypair()?;
    std::fs::write(&key, kp.sk.to_box(Some("Dibber release signing key"))?.into_string())?;
    std::fs::write(dir.join("minisign.pub"), kp.pk.to_box()?.into_string())?;
    println!("{}", kp.pk.to_base64());
    Ok(())
}

fn sign(file: &str) -> Result<()> {
    let text = std::env::var("MINISIGN_SECRET_KEY").map_err(|_| "MINISIGN_SECRET_KEY is not set")?;
    let sk = minisign::SecretKeyBox::from_string(&text)?.into_unencrypted_secret_key()?;
    let name = std::path::Path::new(file).file_name().and_then(|n| n.to_str()).unwrap_or(file);
    let data = std::fs::File::open(file)?;
    let sig = minisign::sign(None, &sk, data, Some(&format!("file:{name}")), None)?;
    std::fs::write(format!("{file}.minisig"), sig.into_string())?;
    Ok(())
}

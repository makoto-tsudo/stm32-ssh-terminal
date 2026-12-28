//! Login and key commands: passwd, auth, authkey, clientkey, knownhosts.

use embedded_io_async::{Read, Write};
use heapless::String;
use zeroize::Zeroize;

use super::{Term, read_line};
use crate::codec;
use crate::config::{AuthKey, COMMENT_MAX, MAX_AUTH_KEYS, PASSWORD_MAX, PASSWORD_MIN};
use crate::ctx::{Ctx, hostname};
use crate::hostkey::fingerprint;

// The messages below spell out these limits.
const _: () = assert!(PASSWORD_MIN == 8 && MAX_AUTH_KEYS == 8);

pub(super) async fn cmd_passwd<T: Read + Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    out!(t, "New password: ");
    let Some(mut p1) = read_line::<T, PASSWORD_MAX>(t, false).await? else { return Ok(()) };
    // Wipe the first entry on every way out, I/O errors included.
    let second = async {
        t.write_str("Retype new password: ").await?;
        read_line::<T, PASSWORD_MAX>(t, false).await
    }
    .await;
    let mut p2 = match second {
        Ok(Some(p)) => p,
        other => {
            p1.as_mut_str().zeroize();
            return other.map(|_| ());
        }
    };
    let result = if p1 != p2 {
        Err("passwords do not match")
    } else if p1.len() < PASSWORD_MIN {
        Err("password must be at least 8 characters")
    } else {
        Ok(crate::config::hash_password(&p1)) // ~0.1 s, outside the settings lock
    };
    p1.as_mut_str().zeroize();
    p2.as_mut_str().zeroize();
    match result {
        Err(e) => out!(t, "passwd: {}\n", e),
        Ok(h) => {
            let r = ctx.config.set(|s| s.password = Some(h)).await;
            let ok = r.is_ok();
            t.saved(r).await?;
            if ok && ctx.config.overwrite_old_copy().await.is_err() {
                out!(t, "warning: the hash of the old password may still be in flash\n");
            }
        }
    }
    Ok(())
}

pub(super) async fn cmd_auth<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    match (args.next(), args.next()) {
        (None, _) => {
            let (pw, pw_set, keys) = ctx.config.with(|s| (s.password_auth, s.password.is_some(), s.auth_keys.len()));
            if ctx.config.damaged() {
                out!(t, "WARNING    settings in flash were damaged: running on defaults,\n");
                out!(t, "           SSH password login off; nothing saved until the next change\n");
            }
            out!(t, "user       {}\n", crate::ssh::USER);
            out!(
                t,
                "password   {} ({})\n",
                if pw { "enabled" } else { "disabled" },
                if pw_set { "set with passwd" } else { "build-time default" }
            );
            out!(t, "publickey  {} authorized key(s)\n", keys);
        }
        (Some("password"), Some(v @ ("on" | "off"))) => {
            let on = v == "on";
            let r = ctx
                .config
                .update(|s| {
                    if !on && s.auth_keys.is_empty() {
                        return Err("add an authorized key first (authkey add), or you would be locked out");
                    }
                    s.password_auth = on;
                    Ok(())
                })
                .await;
            let done = if on { "password login enabled." } else { "password login disabled." };
            t.report("auth", done, r).await?;
            if on && ctx.config.with(|s| s.password.is_none()) {
                out!(t, "note: no password set with 'passwd': the build-time default is in use\n");
            }
        }
        _ => out!(t, "usage: auth [password on|off]\n"),
    }
    Ok(())
}

pub(super) async fn cmd_authkey<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx, rest: &str) -> Result<(), T::Error> {
    let (sub, arg) = rest.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
    match sub {
        "" | "list" => {
            let keys = ctx.config.with(|s| s.auth_keys.clone());
            if keys.is_empty() {
                out!(t, "no authorized keys (add one with: authkey add ssh-ed25519 AAAA... comment)\n");
            }
            for (i, k) in keys.iter().enumerate() {
                out!(t, "{}  {}  {}\n", i + 1, fingerprint(&k.key).as_str(), k.comment.as_str());
            }
        }
        "add" => match codec::parse_openssh_pubkey(arg) {
            Err(e) => out!(t, "authkey: {}\n", e),
            Ok((key, comment)) => {
                let c = truncated::<COMMENT_MAX>(comment);
                let r = ctx
                    .config
                    .update(|s| {
                        if s.is_authorized(&key) {
                            return Err("key already present");
                        }
                        s.auth_keys.push(AuthKey { key, comment: c }).map_err(|_| "too many keys (max 8)")
                    })
                    .await;
                let mut done = String::<96>::new();
                let _ = core::fmt::Write::write_fmt(&mut done, format_args!("added {}.", fingerprint(&key).as_str()));
                t.report("authkey", &done, r).await?;
            }
        },
        "del" => {
            let Some(n) = arg.parse::<usize>().ok().filter(|n| *n >= 1) else {
                out!(t, "usage: authkey del <n>   (numbers from 'authkey list')\n");
                return Ok(());
            };
            let r = ctx
                .config
                .update(|s| {
                    if n > s.auth_keys.len() {
                        return Err("no such key");
                    }
                    if s.auth_keys.len() == 1 && !s.password_auth {
                        return Err("this is the last key and password login is off (auth password on)");
                    }
                    s.auth_keys.remove(n - 1);
                    Ok(())
                })
                .await;
            t.report("authkey", "removed.", r).await?;
        }
        _ => out!(t, "usage: authkey [list|add <ssh-ed25519 AAAA... [comment]>|del <n>]\n"),
    }
    Ok(())
}

pub(super) async fn cmd_clientkey<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    let pk = ctx.config.with(|s| crate::config::client_key(s).verifying_key().to_bytes());
    out!(t, "{}\n", codec::openssh_pubkey_line(&pk, &hostname()).as_str());
    out!(t, "# add this line to ~/.ssh/authorized_keys on the remote host\n");
    Ok(())
}

pub(super) async fn cmd_knownhosts<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    match args.next() {
        None | Some("list") => {
            let hosts = ctx.config.with(|s| s.known_hosts.clone());
            if hosts.is_empty() {
                out!(t, "no known hosts\n");
            }
            for (i, h) in hosts.iter().enumerate() {
                out!(t, "{}  {}:{}  {}\n", i + 1, h.host.as_str(), h.port, fingerprint(&h.key).as_str());
            }
        }
        Some("del") => {
            let Some(n) = args.next().and_then(|a| a.parse::<usize>().ok()).filter(|n| *n >= 1) else {
                out!(t, "usage: knownhosts del <n>\n");
                return Ok(());
            };
            let r = ctx
                .config
                .update(|s| {
                    if n > s.known_hosts.len() {
                        return Err("no such entry");
                    }
                    s.known_hosts.remove(n - 1);
                    Ok(())
                })
                .await;
            t.report("knownhosts", "removed.", r).await?;
        }
        _ => out!(t, "usage: knownhosts [list|del <n>]\n"),
    }
    Ok(())
}

/// The longest prefix of `s` (whole characters) that fits in `N` bytes.
fn truncated<const N: usize>(s: &str) -> String<N> {
    let mut out = String::new();
    for ch in s.chars() {
        if out.push(ch).is_err() {
            break;
        }
    }
    out
}

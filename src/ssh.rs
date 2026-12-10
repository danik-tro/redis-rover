//! SSH tunnels to a Redis server only reachable from another host.
//!
//! A tunnel exists only when asked for: a profile's `ssh` block or `--ssh`.
//! It runs the system `ssh` (`ssh -N -L …`), so the user's `~/.ssh/config`,
//! agent, jump hosts and `known_hosts` apply, and no SSH stack is built in.

use std::{fmt, path::PathBuf};

use serde::Deserialize;

/// `ssh: { host, user, port, identity_file, jump, options }` of a profile.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshProfile {
    /// The SSH host, or a `Host` alias from `~/.ssh/config`.
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// Passed as `-i`; `~/` is expanded.
    #[serde(alias = "identityFile")]
    pub identity_file: Option<PathBuf>,
    /// A jump host, passed as `-J`.
    pub jump: Option<String>,
    /// Extra `-o Key=Value` options.
    #[serde(default)]
    pub options: Vec<String>,
}

/// The SSH host a target is reached through, validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    pub jump: Option<String>,
    pub options: Vec<String>,
}

impl SshTarget {
    /// The profile's `ssh` block, checked.
    ///
    /// # Errors
    ///
    /// A field that is empty or could be read by `ssh` as an option.
    pub fn from_profile(profile: &SshProfile) -> Result<Self, String> {
        let target = Self {
            host: profile.host.clone(),
            user: profile.user.clone(),
            port: profile.port,
            identity_file: profile.identity_file.clone(),
            jump: profile.jump.clone(),
            options: profile.options.clone(),
        };
        target.validate()?;
        Ok(target)
    }

    /// `--ssh [user@]host[:port]`; an IPv6 host with a port goes in brackets
    /// (`[::1]:22`).
    ///
    /// # Errors
    ///
    /// An empty host or user, a bad port, or a value `ssh` could read as an
    /// option.
    pub fn parse_flag(value: &str) -> Result<Self, String> {
        let value = value.trim();
        let value = value.strip_prefix("ssh://").unwrap_or(value);
        let (user, rest) = match value.rsplit_once('@') {
            Some((user, rest)) => (Some(user.to_owned()), rest),
            None => (None, value),
        };
        let (host, port) = split_host_port(rest)?;
        let target = Self {
            host,
            user,
            port,
            identity_file: None,
            jump: None,
            options: Vec::new(),
        };
        target.validate()?;
        Ok(target)
    }

    fn validate(&self) -> Result<(), String> {
        check_word("host", &self.host)?;
        if let Some(user) = &self.user {
            check_word("user", user)?;
            if user.contains('@') {
                return Err("the ssh user can't contain `@`".to_owned());
            }
        }
        if let Some(jump) = &self.jump {
            check_word("jump", jump)?;
        }
        if self.port == Some(0) {
            return Err("the ssh port can't be 0".to_owned());
        }
        for option in &self.options {
            let option = option.trim();
            if option.is_empty() || option.starts_with('-') || !option.contains(['=', ' ']) {
                return Err(format!(
                    "ssh option `{option}` should look like `Key=Value`"
                ));
            }
        }
        Ok(())
    }

    /// `[user@]host`, as `ssh` takes it.
    #[must_use]
    pub fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }
}

/// `deploy@bastion:22 via gw`, for `--print-target`.
impl fmt::Display for SshTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.destination())?;
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        if let Some(jump) = &self.jump {
            write!(f, " via {jump}")?;
        }
        Ok(())
    }
}

/// `host`, `host:22`, `[::1]:22` or a bare IPv6 address.
fn split_host_port(value: &str) -> Result<(String, Option<u16>), String> {
    let parse_port = |port: &str| {
        port.parse::<u16>()
            .map_err(|_| format!("`{port}` is not an ssh port"))
    };
    if let Some(rest) = value.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| "an IPv6 ssh host needs its closing `]`".to_owned())?;
        let port = match after {
            "" => None,
            port => Some(parse_port(port.strip_prefix(':').unwrap_or(port))?),
        };
        return Ok((host.to_owned(), port));
    }
    match value.split_once(':') {
        Some((host, port)) if !port.contains(':') => Ok((host.to_owned(), Some(parse_port(port)?))),
        _ => Ok((value.to_owned(), None)),
    }
}

/// Non-empty, no whitespace, and not starting with `-` (so `ssh` can't read
/// it as an option).
fn check_word(name: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("the ssh {name} is empty"));
    }
    if value.starts_with('-') || value.chars().any(char::is_whitespace) {
        return Err(format!(
            "the ssh {name} `{value}` can't start with `-` or contain spaces"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::{SshProfile, SshTarget};

    fn flag(value: &str) -> (Option<String>, String, Option<u16>) {
        let t = SshTarget::parse_flag(value).unwrap();
        (t.user, t.host, t.port)
    }

    #[test]
    fn the_flag_takes_user_host_and_port() {
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(flag("bastion"), (None, "bastion".into(), None));
        assert_eq!(
            flag("deploy@bastion"),
            (s("deploy"), "bastion".into(), None)
        );
        assert_eq!(
            flag("deploy@bastion:2222"),
            (s("deploy"), "bastion".into(), Some(2222))
        );
        assert_eq!(
            flag("ssh://root@10.0.0.1:22"),
            (s("root"), "10.0.0.1".into(), Some(22))
        );
        assert_eq!(flag("[::1]:2200"), (None, "::1".into(), Some(2200)));
        assert_eq!(flag("::1"), (None, "::1".into(), None));
    }

    #[test]
    fn values_ssh_would_read_as_options_are_refused() {
        for bad in [
            "",
            "-oProxyCommand=x",
            "a@-b",
            "host:0",
            "host:port",
            "@host",
            "a b",
            "[::1",
        ] {
            assert!(SshTarget::parse_flag(bad).is_err(), "accepted {bad:?}");
        }
        let profile = SshProfile {
            host: "h".into(),
            options: vec!["-oProxyCommand=x".into()],
            ..SshProfile::default()
        };
        assert!(SshTarget::from_profile(&profile).is_err());
        let profile = SshProfile {
            host: "h".into(),
            jump: Some("-J".into()),
            ..SshProfile::default()
        };
        assert!(SshTarget::from_profile(&profile).is_err());
    }

    #[test]
    fn display_names_user_port_and_jump() {
        let profile = SshProfile {
            host: "bastion".into(),
            user: Some("deploy".into()),
            port: Some(22),
            jump: Some("gw".into()),
            options: vec!["ServerAliveInterval=15".into()],
            ..SshProfile::default()
        };
        let target = SshTarget::from_profile(&profile).unwrap();
        assert_eq!(target.to_string(), "deploy@bastion:22 via gw");
        assert_eq!(target.destination(), "deploy@bastion");
    }

    #[test]
    fn profiles_refuse_unknown_fields() {
        let parsed: Result<SshProfile, _> = json5::from_str(r#"{ host: "h", hots: "x" }"#);
        assert!(parsed.is_err());
        let parsed: SshProfile =
            json5::from_str(r#"{ host: "h", identityFile: "~/.ssh/k", options: ["A=b"] }"#)
                .unwrap();
        assert_eq!(
            parsed.identity_file.as_deref(),
            Some(std::path::Path::new("~/.ssh/k"))
        );
    }
}

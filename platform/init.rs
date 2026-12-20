// SPDX-License-Identifier: GPL-2.0-only
//! Init system detection, root elevation, sudo execution, and service control.

#![allow(dead_code)]

use std::sync::OnceLock;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, ExitStatus};
use std::io::Write;
use anyhow::{bail, Result};
use crate::platform::DropinFormat;

static IS_SYSTEMD: OnceLock<bool> = OnceLock::new();

/// Detect the init system once, caching the result.
pub fn is_systemd() -> bool {
	*IS_SYSTEMD.get_or_init(|| {
		let openrc = Path::new("/sbin/openrc-run").exists() || Path::new("/run/openrc").exists() || Path::new("/etc/init.d").is_dir();
		debug_log(&format!("is_systemd check: openrc_present={openrc}"));
		if openrc {
			if let Ok(content) = std::fs::read_to_string("/proc/1/comm") {
				if content.trim() == "systemd" {
					debug_log("is_systemd: PID 1 is systemd -> true");
					return true;
				}
			}
			debug_log("is_systemd: OpenRC present, PID 1 not systemd -> false");
			return false;
		}
		let systemctl = Command::new("systemctl")
			.arg("--version")
			.output()
			.map(|o| o.status.success())
			.unwrap_or(false);
		debug_log(&format!("is_systemd: systemctl exists/succeeded={systemctl}"));
		systemctl
	})
}

pub fn debug_log(msg: &str) {
	for path in [
		PathBuf::from("/tmp/llmtune.log"),
		crate::paths::shared_state_dir().join("llmtune.log"),
	] {
		if let Some(parent) = path.parent() {
			let _ = std::fs::create_dir_all(parent);
		}
		if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
			let ts = std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.map(|d| d.as_secs())
				.unwrap_or(0);
			let _ = writeln!(f, "[{ts}] {msg}");
		}
	}
}

/// Check whether a service/unit is active.
pub fn service_active(unit: &str) -> bool {
	if is_systemd() {
		Command::new("systemctl")
			.args(["is-active", "--quiet", unit])
			.status()
			.map(|s| s.success())
			.unwrap_or(false)
	} else {
		let svc = unit.strip_suffix(".service").unwrap_or(unit);
		Command::new("rc-service")
			.args([svc, "status"])
			.status()
			.map(|s| s.success())
			.unwrap_or(false)
	}
}

/// Start or stop a service/unit.
pub fn service_ctl(unit: &str, action: &str) {
	let is_sys = is_systemd();
	let svc = unit.strip_suffix(".service").unwrap_or(unit);
	debug_log(&format!("service_ctl: unit={unit}, action={action}, init_system={}", if is_sys { "systemd" } else { "OpenRC" }));
	// Starting/stopping a system service needs root. Run unprivileged, rc-service
	// exits 1 and the stop silently didn't happen - so a settings re-stage (expose,
	// auth) then hit `load`'s "already served" short-circuit and never applied.
	let argv: Vec<&str> = if is_sys { vec!["systemctl", action, unit] } else { vec!["rc-service", svc, action] };
	let mut cmd = if is_root() {
		let mut c = Command::new(argv[0]);
		c.args(&argv[1..]);
		c
	} else {
		let mut c = Command::new(root_cmd());
		c.args(&argv);
		c
	};
	let res = cmd.status();
	match res {
		Ok(st) => debug_log(&format!("service_ctl {action} on {svc}: exit status {st}")),
		Err(e) => debug_log(&format!("service_ctl {action} on {svc} failed to spawn: {e}")),
	}
	if !is_sys {
		let log_path = format!("/var/log/openrc/{svc}.log");
		if std::path::Path::new(&log_path).exists() {
			if let Ok(content) = std::fs::read_to_string(&log_path) {
				let tail: Vec<&str> = content.lines().rev().take(20).collect();
				if !tail.is_empty() {
					debug_log(&format!("tail of {log_path}:"));
					for l in tail.into_iter().rev() {
						debug_log(&format!("  {l}"));
					}
				}
			}
		}
	}
}

pub fn service_stop(unit: &str) {
	service_ctl(unit, "stop");
}

pub fn detect_init_system() -> &'static str {
	if is_systemd() {
		"systemd"
	} else {
		"OpenRC"
	}
}

// ==========================================================================
// Privileged Execution & Root Helpers (moved from src/swap.rs)
// ==========================================================================

pub fn is_root() -> bool {
	unsafe { libc::geteuid() == 0 }
}

#[derive(Clone, Copy)]
pub enum RootMethod {
	Sudo,
	Doas,
}

pub static ROOT_METHOD: OnceLock<RootMethod> = OnceLock::new();

fn detect_root_method() -> RootMethod {
	// A PATH lookup, not `which doas`: that inherited stdout (printing
	// "/usr/bin/doas" into setup/load output) and needs `which` installed.
	let _has_doas = std::env::var_os("PATH")
		.map(|p| std::env::split_paths(&p).any(|d| d.join("doas").is_file()))
		.unwrap_or(false);

	let has_sudo = Command::new("sudo")
		.args(["-n", "true"])
		.output()
		.map(|o| o.status.success())
		.unwrap_or(false);

	if _has_doas {
		RootMethod::Doas
	} else if has_sudo {
		RootMethod::Sudo
	} else {
		RootMethod::Sudo
	}
}

pub fn root_cmd() -> &'static str {
	ROOT_METHOD.get_or_init(detect_root_method);
	match ROOT_METHOD.get().copied() {
		Some(RootMethod::Sudo) => "sudo",
		Some(RootMethod::Doas) => "doas",
		None => "sudo",
	}
}

static TUI_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_tui_active(active: bool) {
	TUI_ACTIVE.store(active, std::sync::atomic::Ordering::SeqCst);
}

fn tui_active() -> bool {
	TUI_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn must_be_noninteractive(tui_active: bool) -> bool {
	tui_active
}

pub fn privileged_argv<'a>(args: &'a [&'a str], root: bool) -> (&'a str, &'a [&'a str]) {
	if root {
		(args[0], &args[1..])
	} else {
		(root_cmd(), args)
	}
}

pub fn sudo(args: &[&str]) -> Result<()> {
	if args.is_empty() {
		bail!("privileged exec called with an empty argv");
	}
	let (prog, rest) = privileged_argv(args, is_root());
	let noninteractive = !is_root() && must_be_noninteractive(tui_active());
	let mut cmd = Command::new(prog);
	if noninteractive && prog == "sudo" {
		cmd.arg("-n");
	}
	let out = cmd.args(rest).output()?;
	if !out.status.success() {
		if noninteractive {
			bail!(
				"this needs an elevation password, but the interactive TUI can't safely prompt for one \
				 (the prompt would write straight to the terminal ratatui is drawing to, with no \
				 way to type an answer) - run `sudo -v` or authenticate in another terminal first, then retry"
			);
		}
		let stderr = String::from_utf8_lossy(&out.stderr);
		let stderr = stderr.trim();
		if stderr.is_empty() {
			bail!("{} {:?} failed ({})", prog, rest, out.status);
		} else {
			bail!("{} {:?} failed ({}): {}", prog, rest, out.status, stderr);
		}
	}
	Ok(())
}

pub fn sudo_failure_message(
	prog: &str,
	rest: &[&str],
	status: ExitStatus,
	stderr: &[u8],
) -> String {
	let msg = String::from_utf8_lossy(stderr);
	let msg = msg.trim();
	if msg.is_empty() {
		format!("{prog} {rest:?} failed ({status})")
	} else {
		format!("{prog} {rest:?} failed ({status}): {msg}")
	}
}

pub fn sudo_tee(path: &Path, content: &str) -> Result<()> {
	let mut cmd = if is_root() {
		Command::new("tee")
	} else {
		let mut c = Command::new(root_cmd());
		c.arg("tee");
		c
	};
	let mut child = cmd
		.arg(path)
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.spawn()?;
	child
		.stdin
		.take()
		.expect("stdin piped")
		.write_all(content.as_bytes())?;
	let st = child.wait()?;
	if !st.success() {
		bail!("tee {} failed ({st})", path.display());
	}
	Ok(())
}

pub fn sudo_tee_secret(path: &Path, content: &str) -> Result<()> {
	sudo(&["install", "-m", "600", "/dev/null", &path.to_string_lossy()])?;
	sudo_tee(path, content)
}

fn unit_user(unit: &str, fmt: DropinFormat) -> String {
	match fmt {
		DropinFormat::Systemd => unit_user_systemd(unit),
		DropinFormat::OpenRC => openrc_unit_user(unit),
	}
}

fn unit_user_systemd(unit: &str) -> String {
	Command::new("systemctl")
		.args(["show", "-p", "User", "--value", unit])
		.output()
		.ok()
		.and_then(|o| String::from_utf8(o.stdout).ok())
		.map(|s| s.trim().to_string())
		.filter(|s| !s.is_empty())
		.unwrap_or_else(|| "root".to_string())
}

fn openrc_unit_user(unit: &str) -> String {
	let svc = unit.strip_suffix(".service").unwrap_or(unit);
	let conf = PathBuf::from(format!("/etc/conf.d/{svc}"));
	let content = if is_root() {
		std::fs::read_to_string(&conf).unwrap_or_default()
	} else {
		Command::new(root_cmd())
			.args(["cat", &conf.to_string_lossy()])
			.output()
			.ok()
			.and_then(|o| String::from_utf8(o.stdout).ok())
			.unwrap_or_default()
	};
	content
		.lines()
		.find(|l| l.starts_with("RC_USER="))
		.and_then(|l| l.strip_prefix("RC_USER="))
		.map(|s| s.trim().to_string())
		.filter(|s| !s.is_empty())
		.unwrap_or_else(|| "root".to_string())
}

pub fn write_api_key_file(unit: &str, key: &str, fmt: DropinFormat) -> Result<String> {
	let path = crate::paths::shared_state_dir().join("api-key");
	let path_s = path.to_string_lossy().to_string();
	let user = unit_user(unit, fmt);
	if let Some(parent) = path.parent() {
		sudo(&["mkdir", "-p", &parent.to_string_lossy()])?;
	}
	sudo_tee_secret(&path, key)?;
	sudo(&["chown", "--", &user, &path_s])?;
	Ok(path_s)
}

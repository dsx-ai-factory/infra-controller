use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command as TokioCommand;
use tokio::time::timeout;

use crate::{Finding, RequestedCheck};

const MAX_DIAGNOSTIC_OUTPUT: usize = 4096;

type CheckHandler = fn(
    &Value,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<Finding>, String>> + Send + '_>,
>;

fn dcgm_diagnostic_handler(
    parameters: &Value,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Finding>, String>> + Send + '_>>
{
    Box::pin(run_dcgm_diagnostic(parameters))
}

const CHECKS: &[(&str, CheckHandler)] = &[("dcgm-diagnostic", dcgm_diagnostic_handler)];

/// Returns the baseline checks used when the site provides no explicit check list.
pub(crate) fn default_checks() -> Vec<RequestedCheck> {
    vec![RequestedCheck {
        name: "dcgm-diagnostic".to_owned(),
        parameters: serde_json::json!({ "runLevel": 3 }),
    }]
}

/// Dispatches one named basic check and returns a finding only when it fails.
pub(crate) async fn run_check(check: &RequestedCheck) -> Result<Option<Finding>, String> {
    let (_, handler) = CHECKS
        .iter()
        .find(|(name, _)| *name == check.name)
        .ok_or_else(|| format!("unsupported basic check {:?}", check.name))?;
    handler(&check.parameters).await
}

/// Runs `command` to completion, bounded by `limit`.
///
/// A timeout cancels the wait but does not by itself end the child, so on expiry
/// the child is explicitly killed and reaped before this returns: nothing of it
/// may still be running when the caller carries on, because DCGM must not start
/// while a timed-out nvidia-smi still holds the GPU.
///
/// The exit status is awaited before the output is collected — the second `wait`
/// inside `wait_with_output` returns the cached status at once — so the child's
/// handle is still owned here and can be terminated by hand. `kill_on_drop`
/// remains as the safeguard for an unexpected drop of the handle. Callers only
/// run commands that print little enough for their pipes to be read after exit.
async fn output_within(
    command: &mut TokioCommand,
    limit: Duration,
    what: &str,
) -> Result<Output, String> {
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("{what}: {error}"))?;

    match timeout(limit, child.wait()).await {
        Ok(Ok(_)) => child
            .wait_with_output()
            .await
            .map_err(|error| format!("{what}: {error}")),
        Ok(Err(error)) => Err(format!("{what}: {error}")),
        Err(_elapsed) => {
            child
                .kill()
                .await
                .map_err(|error| format!("{what}: terminate: {error}"))?;
            child
                .wait()
                .await
                .map_err(|error| format!("{what}: reap: {error}"))?;
            Err(format!("{what}: timed out after {}s", limit.as_secs()))
        }
    }
}

/// Ensures GPU persistence mode is enabled on all GPUs.
/// Uses nvidia-smi to enable persistence mode, which works in the chroot environment.
/// Returns Ok(()) if persistence mode is already enabled or was enabled successfully.
async fn ensure_gpu_persistence_mode(
    host_root: &Path,
    nvidia_smi_path: &str,
) -> Result<(), String> {
    const NVSMI_TIMEOUT: Duration = Duration::from_secs(30);

    // Get list of GPU UUIDs
    let mut command = TokioCommand::new("chroot");
    command.env("LC_ALL", "C").arg(host_root).args([
        nvidia_smi_path,
        "--query-gpu=uuid",
        "--format=csv,noheader",
    ]);
    let output = output_within(&mut command, NVSMI_TIMEOUT, "query GPU UUIDs").await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("failed to query GPUs: {}", stderr.trim()));
    }

    let gpu_uuids = String::from_utf8_lossy(&output.stdout);
    let uuids: Vec<&str> = gpu_uuids
        .trim()
        .split('\n')
        .filter(|s| !s.is_empty())
        .collect();

    if uuids.is_empty() {
        tracing::warn!("no GPUs found, skipping persistence mode enable");
        return Ok(());
    }

    // Enable persistence mode on each GPU. A GPU whose nvidia-smi timed out or
    // failed is left to the next check: the other GPUs still get their mode
    // enabled, and no timed-out child outlives this loop.
    for uuid in uuids {
        let mut command = TokioCommand::new("chroot");
        command
            .env("LC_ALL", "C")
            .arg(host_root)
            .args([nvidia_smi_path, "-i", uuid, "-pm", "1"]);
        match output_within(
            &mut command,
            NVSMI_TIMEOUT,
            &format!("enable persistence mode for GPU {uuid}"),
        )
        .await
        {
            Ok(result) => {
                if !result.status.success() {
                    let stderr = String::from_utf8_lossy(&result.stderr);
                    tracing::warn!(
                        "failed to enable persistence mode for GPU {}: {}",
                        uuid,
                        stderr.trim()
                    );
                    // Continue with other GPUs - don't fail the whole check
                }
            }
            Err(error) => tracing::warn!("{error}"),
        }
    }

    Ok(())
}

/// Runs the configured host DCGM diagnostic and preserves diagnostic failures as findings.
async fn run_dcgm_diagnostic(parameters: &Value) -> Result<Option<Finding>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Parameters {
        #[serde(default = "default_level")]
        run_level: u8,
        #[serde(default = "default_dcgmi_path")]
        dcgmi_path: String,
        #[serde(default = "default_nvidia_smi_path")]
        nvidia_smi_path: String,
    }
    let parameters = serde_json::from_value::<Parameters>(parameters.clone())
        .map_err(|error| format!("parse dcgm-diagnostic parameters: {error}"))?;
    let level = parameters.run_level;
    if !matches!(level, 1 | 3) {
        return Err("dcgm-diagnostic runLevel must be 1 or 3".to_owned());
    }

    let host_root = Path::new("/host");

    // Ensure GPU persistence mode is enabled before running DCGM diagnostic
    // This prevents "Persistence Mode" failures in the diagnostic output
    if let Err(e) = ensure_gpu_persistence_mode(host_root, &parameters.nvidia_smi_path).await {
        // Log the error but continue - the diagnostic will fail with a clear message if persistence mode is needed
        tracing::warn!("failed to ensure GPU persistence mode: {}", e);
    }

    let dcgmi_path = host_binary_path(host_root, &parameters.dcgmi_path)?;
    validate_host_dcgm(&dcgmi_path)?;
    let command = dcgm_command(host_root, &parameters.dcgmi_path, level)
        .output()
        .map_err(|error| format!("run host dcgmi: {error}"))?;
    let output = bounded_output(&command.stdout, &command.stderr);
    if chroot_invocation_failed(&command) {
        return Err(format!("run host dcgmi: {output}"));
    }
    Ok((!command.status.success()).then(|| Finding {
        name: "dcgm-diagnostic",
        message: if output.is_empty() {
            format!("DCGM diagnostic level {level} failed")
        } else {
            output
        },
    }))
}

/// Checks that the selected DCGM executable exists in the mounted host root.
fn validate_host_dcgm(path: &Path) -> Result<(), String> {
    if path.is_file() {
        Ok(())
    } else {
        Err(format!("host DCGM is unavailable at {}", path.display()))
    }
}

/// Maps a validated absolute host path to its location below the `/host` mount.
fn host_binary_path(host_root: &Path, binary_path: &str) -> Result<PathBuf, String> {
    let binary_path = Path::new(binary_path);
    if !binary_path.is_absolute()
        || binary_path
            .components()
            .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
    {
        return Err(
            "dcgm-diagnostic dcgmiPath must be an absolute host path without traversal".to_owned(),
        );
    }
    let relative = binary_path
        .strip_prefix("/")
        .map_err(|_| "dcgm-diagnostic dcgmiPath must be an absolute host path".to_owned())?;
    Ok(host_root.join(relative))
}

/// Builds a locale-stable chroot invocation for the selected host DCGM executable.
fn dcgm_command(host_root: &Path, binary_path: &str, level: u8) -> Command {
    let mut command = Command::new("chroot");
    command
        .env("LC_ALL", "C")
        .arg(host_root)
        .args([binary_path, "diag", "-r"])
        .arg(level.to_string());
    command
}

fn default_level() -> u8 {
    3
}

fn default_dcgmi_path() -> String {
    "/usr/bin/dcgmi".to_owned()
}

fn default_nvidia_smi_path() -> String {
    "/usr/bin/nvidia-smi".to_owned()
}

/// Identifies GNU chroot errors without reclassifying a DCGM diagnostic exit code.
fn chroot_invocation_failed(command: &Output) -> bool {
    matches!(command.status.code(), Some(125..=127))
        && String::from_utf8_lossy(&command.stderr).starts_with("chroot: ")
}

/// Combines diagnostic output and bounds it without splitting a UTF-8 character.
fn bounded_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut output = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
    if output.len() > MAX_DIAGNOSTIC_OUTPUT {
        let mut end = MAX_DIAGNOSTIC_OUTPUT;
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
    }
    output.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn defaults_to_the_dcgm_check() {
        let checks = default_checks();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "dcgm-diagnostic");
        assert_eq!(checks[0].parameters["runLevel"], 3);
    }

    #[tokio::test]
    async fn rejects_unknown_checks() {
        let check = RequestedCheck {
            name: "unknown".to_owned(),
            parameters: serde_json::json!({}),
        };
        assert!(run_check(&check).await.unwrap_err().contains("unsupported"));
    }

    #[tokio::test]
    async fn rejects_invalid_dcgm_level_before_execution() {
        let check = RequestedCheck {
            name: "dcgm-diagnostic".to_owned(),
            parameters: serde_json::json!({ "runLevel": 2 }),
        };
        assert!(run_check(&check).await.unwrap_err().contains("runLevel"));
    }

    #[test]
    fn bounds_diagnostic_output() {
        let output = bounded_output(&vec![b'x'; MAX_DIAGNOSTIC_OUTPUT + 1], b"");
        assert!(output.len() <= MAX_DIAGNOSTIC_OUTPUT);
    }

    #[test]
    fn bounds_diagnostic_output_at_a_utf8_boundary() {
        let mut output = vec![b'x'; MAX_DIAGNOSTIC_OUTPUT - 1];
        output.extend_from_slice("é".as_bytes());
        assert_eq!(
            bounded_output(&output, b""),
            "x".repeat(MAX_DIAGNOSTIC_OUTPUT - 1)
        );
    }

    #[test]
    fn recognizes_chroot_startup_diagnostics() {
        let output = Output {
            status: std::process::ExitStatus::from_raw(127 << 8),
            stdout: vec![],
            stderr: b"chroot: failed to run command '/usr/bin/dcgmi': No such file or directory\n"
                .to_vec(),
        };
        assert!(chroot_invocation_failed(&output));
    }

    #[test]
    fn rejects_missing_host_dcgm() {
        let path = std::env::temp_dir().join(format!("nico-basic-plugin-{}", std::process::id()));
        assert!(validate_host_dcgm(&path).unwrap_err().contains("host DCGM"));
    }

    #[test]
    fn constructs_host_dcgm_command() {
        let command = dcgm_command(Path::new("/host"), "/usr/bin/dcgmi", 3);
        assert_eq!(command.get_program(), "chroot");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec!["/host", "/usr/bin/dcgmi", "diag", "-r", "3"]
        );
    }

    #[test]
    fn supports_a_configured_host_dcgmi_path() {
        assert_eq!(
            host_binary_path(Path::new("/host"), "/opt/dcgm/bin/dcgmi").unwrap(),
            Path::new("/host/opt/dcgm/bin/dcgmi")
        );
    }

    #[test]
    fn rejects_non_host_or_traversing_dcgmi_paths() {
        for path in ["dcgmi", "/usr/bin/../dcgmi"] {
            assert!(host_binary_path(Path::new("/host"), path).is_err());
        }
    }

    /// A child that hangs must be gone before `output_within` reports the timeout,
    /// because DCGM is started only once this check has finished: a timed-out
    /// nvidia-smi that still held the GPU would otherwise run alongside it.
    /// The child records its pid and hangs, so the test can look the pid up
    /// afterwards; a pid that survives means it was neither killed nor reaped.
    #[tokio::test]
    async fn a_timed_out_child_is_terminated_and_reaped() {
        let pid_file = std::env::temp_dir().join(format!(
            "nico-basic-plugin-timeout-{}-{}",
            std::process::id(),
            "hanging"
        ));
        let _ = std::fs::remove_file(&pid_file);

        let mut command = TokioCommand::new("sh");
        command
            .arg("-c")
            .arg(format!("echo $$ > '{}'; exec sleep 60", pid_file.display()))
            .kill_on_drop(true);

        let error = output_within(&mut command, Duration::from_millis(200), "test command")
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");

        let pid = std::fs::read_to_string(&pid_file)
            .expect("the child must have recorded its pid before hanging")
            .trim()
            .to_owned();
        // `kill -0` still succeeds for a zombie, so this fails both for a child
        // left running and for one killed but never reaped.
        let still_present = std::process::Command::new("kill")
            .arg("-0")
            .arg(&pid)
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        assert!(
            !still_present,
            "a timed-out child must be terminated and reaped, but pid {pid} is still present"
        );
        let _ = std::fs::remove_file(&pid_file);
    }

    /// The exit status is awaited before the pipes are read, so a child that
    /// exits in time still reports its status and both streams.
    #[tokio::test]
    async fn a_child_that_exits_in_time_reports_its_output() {
        let mut command = TokioCommand::new("sh");
        command
            .arg("-c")
            .arg("echo out; echo err >&2; exit 3")
            .kill_on_drop(true);

        let output = output_within(&mut command, Duration::from_secs(30), "test command")
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }
}

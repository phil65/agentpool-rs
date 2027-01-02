//! A small snapshot of the machine for the prompt queue, and ancestor checks for nested clients.
//! Missing measurements stay absent.

use serde_json::{Map, Value, json};

pub(crate) fn snapshot() -> Value {
    if let Some(override_value) = test_override() {
        return override_value;
    }
    let mut machine = Map::new();
    if let Ok(cpus) = std::thread::available_parallelism() {
        machine.insert("cpus".into(), json!(cpus.get()));
    }
    measure(&mut machine);
    Value::Object(machine)
}

/// Tests can inject a deterministic `machine` snapshot via JSON or a file path in
/// `AGENTPOOL_MCP_TEST_MACHINE` so they do not depend on the host's real memory/load.
fn test_override() -> Option<Value> {
    let raw = std::env::var("AGENTPOOL_MCP_TEST_MACHINE").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).ok()
    } else {
        let text = std::fs::read_to_string(trimmed).ok()?;
        serde_json::from_str(&text).ok()
    }
}

#[cfg(target_os = "linux")]
fn measure(machine: &mut Map<String, Value>) {
    use std::fs::read_to_string;

    if let Ok(info) = read_to_string("/proc/meminfo") {
        let mut memory = Map::new();
        for line in info.lines() {
            let mut fields = line.split_whitespace();
            let key = match fields.next() {
                Some("MemTotal:") => "total",
                Some("MemAvailable:") => "available",
                _ => continue,
            };
            if let Some(kib) = fields.next().and_then(|n| n.parse::<u64>().ok()) {
                memory.insert(key.into(), json!(kib * 1024));
            }
        }
        if !memory.is_empty() {
            machine.insert("memory".into(), Value::Object(memory));
        }
    }
    if let Ok(load) = read_to_string("/proc/loadavg")
        && let Some(one) = load
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
    {
        machine.insert("load".into(), json!(one));
    }
    if let Ok(text) = read_to_string("/proc/pressure/memory") {
        let mut pressure = Map::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            if let Some(kind @ ("some" | "full")) = fields.next()
                && let Some(percent) =
                    fields.find_map(|v| v.strip_prefix("avg10=")?.parse::<f64>().ok())
            {
                pressure.insert(kind.into(), json!(percent));
            }
        }
        if !pressure.is_empty() {
            machine.insert("pressure".into(), Value::Object(pressure));
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn measure(machine: &mut Map<String, Value>) {
    use sysinfo::{MemoryRefreshKind, System};

    if let Ok(mut system) = System::new() {
        system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        let total = system.total_memory();
        if total > 0 {
            machine.insert(
                "memory".into(),
                json!({
                    "total": total,
                    "available": system.available_memory(),
                }),
            );
        }
    }
    if let Ok(load) = System::load_average() {
        machine.insert("load".into(), json!(load.one));
    }
}

/// Whether a connecting client process descends from this server (for example an agent we spawned
/// that runs its own `agentpool-mcp` client). Prompts from such a client may be waited on by a
/// running turn and must not wait in the queue.
///
/// Walks the process ancestry once per connection, so it works even when an agent clears its child
/// environment (as Codex does for MCP servers). Process ancestry cannot be traced across PID
/// namespaces or launchers that detach into another process tree; if the ancestry cannot be read,
/// returns `true` (prefer starting one too many to deadlocking).
pub fn nested_client(pid: Option<u32>) -> bool {
    let Some(mut pid) = pid else { return true };
    let me = std::process::id();
    if pid == me {
        return true;
    }

    #[cfg(target_os = "linux")]
    {
        fn parent(pid: u32) -> Option<u32> {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            stat.rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        }

        for _ in 0..128 {
            if pid <= 1 {
                return false;
            }
            let Some(next) = parent(pid) else {
                return true;
            };
            if next == me {
                return true;
            }
            if next <= 1 || next == pid {
                return false;
            }
            pid = next;
        }
        true
    }

    #[cfg(not(target_os = "linux"))]
    {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

        let Ok(mut system) = System::new() else {
            return true;
        };
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        // If we cannot see the connecting process at all, fail open.
        if system.process(Pid::from_u32(pid)).is_none() {
            return true;
        }
        for _ in 0..128 {
            let Some(process) = system.process(Pid::from_u32(pid)) else {
                // On Windows, ancestors like userinit.exe exit after starting explorer.exe,
                // leaving a dead parent PID. Our own server is alive, so a dead ancestor cannot
                // be us.
                return false;
            };
            let Some(next) = process.parent().map(Pid::as_u32) else {
                return false;
            };
            if next == me {
                return true;
            }
            if next <= 1 || next == pid {
                return false;
            }
            pid = next;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_reports_cpus_and_memory_in_bytes() {
        let snap = snapshot();
        assert!(snap["cpus"].as_u64().is_some_and(|n| n >= 1), "{snap}");
        let mem = &snap["memory"];
        assert!(
            mem["total"].as_u64().is_some_and(|n| n > 1024 * 1024),
            "{snap}"
        );
        assert!(mem["available"].as_u64().is_some(), "{snap}");
    }

    #[test]
    fn nested_client_recognizes_self_and_root_correctly() {
        assert!(nested_client(None));
        assert!(nested_client(Some(std::process::id())));
        #[cfg(target_os = "linux")]
        assert!(!nested_client(Some(1)));
    }
}

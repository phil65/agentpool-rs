//! A small snapshot for the queue. Missing measurements stay absent.
use serde_json::{Value, json};

pub(crate) fn snapshot() -> Value {
    let mut machine = json!({"memory": {}});
    if let Ok(cpus) = std::thread::available_parallelism() {
        machine["cpus"] = json!(cpus.get());
    }
    measure(&mut machine);
    machine
}

#[cfg(target_os = "linux")]
fn measure(machine: &mut Value) {
    use std::fs::read_to_string;

    if let Ok(info) = read_to_string("/proc/meminfo") {
        for line in info.lines() {
            let mut fields = line.split_whitespace();
            let key = match fields.next() {
                Some("MemTotal:") => "total",
                Some("MemAvailable:") => "available",
                _ => continue,
            };
            if let Some(kib) = fields.next().and_then(|n| n.parse::<u64>().ok()) {
                machine["memory"][key] = json!(kib * 1024);
            }
        }
    }
    if let Ok(load) = read_to_string("/proc/loadavg")
        && let Some(one) = load.split_whitespace().next().and_then(|s| s.parse::<f64>().ok())
    {
        machine["load"] = json!(one);
    }
    if let Ok(pressure) = read_to_string("/proc/pressure/memory") {
        for line in pressure.lines() {
            let mut fields = line.split_whitespace();
            if let Some(kind @ ("some" | "full")) = fields.next()
                && let Some(percent) = fields.find_map(|v| v.strip_prefix("avg10=")?.parse::<f64>().ok())
            {
                machine["pressure"][kind] = json!(percent);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn measure(machine: &mut Value) {
    use sysinfo::System;

    if let Ok(mut system) = System::new() {
        system.refresh_memory();
        if system.total_memory() > 0 {
            machine["memory"] = json!({"total":system.total_memory(), "available":system.available_memory()});
        }
    }
    if let Ok(load) = System::load_average() {
        machine["load"] = json!(load.one);
    }
}

/// A forwarding client started by one of our agents (or by a tool or hook) may
/// be needed by a running turn. Walk once per connection, even across wrappers
/// which clear the environment. If the chain breaks, let the client through.
pub fn nested_client(pid: Option<u32>) -> bool {
    #[cfg(target_os = "linux")]
    fn parent(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
    }

    #[cfg(not(target_os = "linux"))]
    let parent = {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
        let Ok(mut system) = System::new() else { return true };
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
        move |pid| system.process(Pid::from_u32(pid))?.parent().map(Pid::as_u32)
    };

    let Some(mut pid) = pid else { return true };
    for _ in 0..128 {
        if pid == std::process::id() {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        let Some(next) = parent(pid) else { return true };
        pid = next;
    }
    true
}

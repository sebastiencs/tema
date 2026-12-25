use std::fs;

/// Snapshot of current user and host system metadata for the Users & About page.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SystemAboutInfo {
    pub username: String,
    pub display_name: String,
    pub hostname: String,
    pub os_name: String,
    pub kernel: String,
    pub cpu_model: String,
    pub memory_total: String,
    pub shell_version: String,
}

impl SystemAboutInfo {
    /// Collect user and system metadata from the local environment and `/proc`/`/etc`.
    pub fn collect() -> Self {
        let username = read_env_non_empty("USER")
            .or_else(|| read_env_non_empty("LOGNAME"))
            .unwrap_or_else(|| "unknown".to_string());

        let display_name = fs::read_to_string("/etc/passwd")
            .ok()
            .and_then(|passwd| parse_passwd_display_name(&passwd, &username))
            .unwrap_or_else(|| username.clone());

        let hostname = read_trimmed_non_empty("/proc/sys/kernel/hostname")
            .or_else(|| read_trimmed_non_empty("/etc/hostname"))
            .unwrap_or_else(|| "Unknown".to_string());

        let os_name = fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|os_release| parse_os_pretty_name(&os_release))
            .unwrap_or_else(|| "Unknown".to_string());

        let kernel = read_trimmed_non_empty("/proc/sys/kernel/osrelease")
            .unwrap_or_else(|| "Unknown".to_string());

        let cpu_model = fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|cpuinfo| parse_cpu_model(&cpuinfo))
            .unwrap_or_else(|| "Unknown".to_string());

        let memory_total = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|meminfo| parse_mem_total_gib(&meminfo))
            .unwrap_or_else(|| "Unknown".to_string());

        let shell_version = env!("CARGO_PKG_VERSION").to_string();

        Self {
            username,
            display_name,
            hostname,
            os_name,
            kernel,
            cpu_model,
            memory_total,
            shell_version,
        }
    }
}

fn read_env_non_empty(key: &str) -> Option<String> {
    let val = std::env::var(key).ok()?;
    let trimmed = val.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_trimmed_non_empty(path: &str) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Extract `PRETTY_NAME` from `/etc/os-release` content.
pub fn parse_os_pretty_name(os_release: &str) -> Option<String> {
    for line in os_release.lines() {
        let trimmed_line = line.trim();
        if let Some(raw_val) = trimmed_line.strip_prefix("PRETTY_NAME=") {
            let val = raw_val.trim();
            let unquoted = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(val)
                .trim();
            return (!unquoted.is_empty()).then(|| unquoted.to_string());
        }
    }
    None
}

/// Extract the first `model name` value from `/proc/cpuinfo` content.
pub fn parse_cpu_model(cpuinfo: &str) -> Option<String> {
    for line in cpuinfo.lines() {
        if let Some((key, val)) = line.split_once(':') {
            if key.trim() == "model name" {
                let model = val.trim();
                return (!model.is_empty()).then(|| model.to_string());
            }
        }
    }
    None
}

/// Extract `MemTotal` from `/proc/meminfo` content and format it in GiB.
pub fn parse_mem_total_gib(meminfo: &str) -> Option<String> {
    for line in meminfo.lines() {
        if let Some((key, val)) = line.split_once(':') {
            if key.trim() == "MemTotal" {
                let kib: u64 = val.split_whitespace().next()?.parse().ok()?;
                let gib = kib as f64 / (1024.0 * 1024.0);
                return Some(format!("{gib:.1} GiB"));
            }
        }
    }
    None
}

/// Extract the GECOS display name (first comma-separated segment of field 5) for `username`.
pub fn parse_passwd_display_name(passwd: &str, username: &str) -> Option<String> {
    if username.is_empty() {
        return None;
    }
    for line in passwd.lines() {
        if line.split(':').next() == Some(username) {
            let gecos = line.split(':').nth(4)?;
            let name = gecos.split(',').next()?.trim();
            return (!name.is_empty()).then(|| name.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_parsers_extract_os_cpu_memory_and_display_name() {
        let os_release = "\
NAME=\"Arch Linux\"
PRETTY_NAME=\"Arch Linux\"
ID=arch
";
        assert_eq!(parse_os_pretty_name(os_release), Some("Arch Linux".to_string()));
        assert_eq!(
            parse_os_pretty_name("PRETTY_NAME='Debian GNU/Linux 12 (bookworm)'\n"),
            Some("Debian GNU/Linux 12 (bookworm)".to_string())
        );
        assert_eq!(parse_os_pretty_name("PRETTY_NAME=NixOS\n"), Some("NixOS".to_string()));
        assert_eq!(parse_os_pretty_name("PRETTY_NAME=\"\"\n"), None);
        assert_eq!(parse_os_pretty_name("NAME=Ubuntu\n"), None);

        let cpuinfo = "\
processor\t: 0
vendor_id\t: GenuineIntel
model name\t: Intel(R) Core(TM) i7-12700H
cpu MHz\t\t: 2300.000

processor\t: 1
model name\t: Intel(R) Core(TM) i7-12700H
";
        assert_eq!(parse_cpu_model(cpuinfo), Some("Intel(R) Core(TM) i7-12700H".to_string()));
        assert_eq!(parse_cpu_model("model name\t:   \n"), None);
        assert_eq!(parse_cpu_model("processor\t: 0\n"), None);

        let meminfo = "\
MemTotal:       32768000 kB
MemFree:        12345678 kB
";
        assert_eq!(parse_mem_total_gib(meminfo), Some("31.2 GiB".to_string()));
        assert_eq!(parse_mem_total_gib("MemTotal:       notanumber kB\n"), None);
        assert_eq!(parse_mem_total_gib("MemFree:        1234 kB\n"), None);

        let passwd = "\
root:x:0:0:root:/root:/bin/bash
alice:x:1000:1000:Alice Example,Room 42,555-1234:/home/alice:/bin/zsh
bob:x:1001:1001:,Room 99:/home/bob:/bin/bash
charlie:x:1002:1002::/home/charlie:/bin/bash
";
        assert_eq!(parse_passwd_display_name(passwd, "alice"), Some("Alice Example".to_string()));
        assert_eq!(parse_passwd_display_name(passwd, "bob"), None);
        assert_eq!(parse_passwd_display_name(passwd, "charlie"), None);
        assert_eq!(parse_passwd_display_name(passwd, "dave"), None);
        assert_eq!(parse_passwd_display_name(passwd, ""), None);
    }
}

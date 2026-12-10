/// Build script that embeds a compile timestamp as an environment variable.
/// This gives every build a unique identifier for verifying deployment.
fn main() {
    // Embed compile timestamp so we can verify which build is running.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Format as a readable timestamp (UTC)
    let secs_per_min = 60u64;
    let secs_per_hour = 3600u64;
    let secs_per_day = 86400u64;

    // Simple date/time calculation (good enough for a build stamp)
    let days = now / secs_per_day;
    let time_of_day = now % secs_per_day;
    let hour = time_of_day / secs_per_hour;
    let minute = (time_of_day % secs_per_hour) / secs_per_min;
    let second = time_of_day % secs_per_min;

    // Days since epoch to Y-M-D (simplified)
    let (year, month, day) = days_to_ymd(days);

    let build_id = format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z ({now})"
    );

    println!("cargo:rustc-env=SPAMBAYES_BUILD_ID={build_id}");
    // Also embed the crate version from Cargo.toml as a compile-time constant.
    // This allows the updater to compare the running version against a remote manifest.
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    println!("cargo:rustc-env=SPAMBAYES_VERSION={version}");
    // Embed the raw build number (Unix timestamp) for fine-grained build comparison.
    println!("cargo:rustc-env=SPAMBAYES_BUILD_NUMBER={now}");

    // Embed a Win32 version resource into the DLL so that Windows file-version
    // metadata (Explorer "Details" tab, installers checking FILEVERSION, etc.)
    // reflects the real crate version. Without this the DLL reports 0.0.0.0,
    // which makes external "current version" detection unreliable even when the
    // updater's own embedded SPAMBAYES_VERSION string is correct.
    #[cfg(windows)]
    embed_version_resource(&version);

    // Tell Cargo to always re-run this build script so the timestamp updates
    // on every build. Using a non-existent file means "always dirty".
    println!("cargo:rerun-if-changed=__always_rebuild__");
}

/// Compile a Windows version-info resource carrying both the numeric
/// FILEVERSION/PRODUCTVERSION (four u16 fields) and the full SemVer string
/// (which may include a pre-release suffix like `-alpha.6`).
#[cfg(windows)]
fn embed_version_resource(version: &str) {
    // Split off any pre-release suffix (e.g. "0.3.0-alpha.6" -> "0.3.0", "alpha.6").
    let (numeric, prerelease) = match version.split_once('-') {
        Some((num, pre)) => (num, Some(pre)),
        None => (version, None),
    };

    let mut parts = numeric.split('.').filter_map(|s| s.parse::<u16>().ok());
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);

    // Encode the pre-release number into the 4th FILEVERSION field so alpha.6
    // and alpha.7 produce distinct numeric versions. 0 means "final release".
    let build_field = prerelease
        .and_then(|pre| pre.rsplit('.').next())
        .and_then(|n| n.parse::<u16>().ok())
        .unwrap_or(0);

    let mut res = winresource::WindowsResource::new();
    // Application icon (resource id 1) shared by the DLL and the exe files.
    let icon = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("assets")
        .join("spambayes.ico");
    if icon.is_file() {
        res.set_icon_with_id(&icon.to_string_lossy(), "1");
    } else {
        println!("cargo:warning=icon not found at {}", icon.display());
    }
    res.set_version_info(
        winresource::VersionInfo::FILEVERSION,
        (u64::from(major) << 48)
            | (u64::from(minor) << 32)
            | (u64::from(patch) << 16)
            | u64::from(build_field),
    );
    res.set_version_info(
        winresource::VersionInfo::PRODUCTVERSION,
        (u64::from(major) << 48)
            | (u64::from(minor) << 32)
            | (u64::from(patch) << 16)
            | u64::from(build_field),
    );
    res.set("FileVersion", version);
    res.set("ProductVersion", version);
    res.set("ProductName", "SpamBayes Outlook Add-in");
    res.set("FileDescription", "SpamBayes Outlook Add-in");
    res.set("CompanyName", "SpamBayes Project");
    res.set("OriginalFilename", "spambayes_addin.dll");
    res.set("InternalName", "spambayes_addin");
    res.set(
        "LegalCopyright",
        "Copyright (C) 2026 Douglas Farrell. Licensed under the GNU Affero General Public License v3.0 (AGPL-3.0).",
    );

    if let Err(e) = res.compile() {
        // Don't fail the whole build if the resource compiler is unavailable;
        // the runtime SPAMBAYES_VERSION string is still correct.
        println!("cargo:warning=failed to embed version resource: {e}");
    }
}

fn days_to_ymd(mut days: u64) -> (u64, u64, u64) {
    // Compute year/month/day from days since Unix epoch (1970-01-01)
    let mut year = 1970u64;
    loop {
        let days_in_year = if is_leap(year) { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }

    let leap = is_leap(year);
    let month_days: [u64; 12] = [
        31,
        if leap { 29 } else { 28 },
        31, 30, 31, 30, 31, 31, 30, 31, 30, 31,
    ];

    let mut month = 1u64;
    for &md in &month_days {
        if days < md {
            break;
        }
        days -= md;
        month += 1;
    }

    (year, month, days + 1)
}

fn is_leap(year: u64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

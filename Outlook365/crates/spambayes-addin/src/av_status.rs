//! Windows Security Center antivirus status, for diagnosing Outlook's
//! "A program is trying to access email address information" prompt.
//!
//! Outlook shows that prompt when Security Center reports the antivirus as
//! missing, off, snoozed or out of date. This module only reads and describes
//! that status; it changes nothing.

use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::SecurityCenter::{
    IWSCProductList, WscGetSecurityProviderHealth, WSCProductList,
    WSC_SECURITY_PRODUCT_STATE_EXPIRED, WSC_SECURITY_PRODUCT_STATE_OFF,
    WSC_SECURITY_PRODUCT_STATE_ON, WSC_SECURITY_PRODUCT_STATE_SNOOZED,
    WSC_SECURITY_PRODUCT_UP_TO_DATE, WSC_SECURITY_PROVIDER_ANTIVIRUS,
    WSC_SECURITY_PROVIDER_HEALTH, WSC_SECURITY_PROVIDER_HEALTH_GOOD,
    WSC_SECURITY_PROVIDER_HEALTH_NOTMONITORED, WSC_SECURITY_PROVIDER_HEALTH_POOR,
    WSC_SECURITY_PROVIDER_HEALTH_SNOOZE,
};

fn health_name(h: WSC_SECURITY_PROVIDER_HEALTH) -> &'static str {
    if h == WSC_SECURITY_PROVIDER_HEALTH_GOOD {
        "GOOD"
    } else if h == WSC_SECURITY_PROVIDER_HEALTH_NOTMONITORED {
        "NOT_MONITORED"
    } else if h == WSC_SECURITY_PROVIDER_HEALTH_POOR {
        "POOR"
    } else if h == WSC_SECURITY_PROVIDER_HEALTH_SNOOZE {
        "SNOOZE"
    } else {
        "UNKNOWN"
    }
}

/// True when Security Center reports the antivirus as healthy. Outlook shows
/// its programmatic-access prompt for untrusted objects when this is false.
/// An unreadable status counts as unhealthy.
#[must_use]
pub fn antivirus_healthy() -> bool {
    let mut health = WSC_SECURITY_PROVIDER_HEALTH_GOOD;
    // SAFETY: `health` is a valid out pointer for the duration of the call.
    unsafe { WscGetSecurityProviderHealth(WSC_SECURITY_PROVIDER_ANTIVIRUS.0 as u32, &raw mut health) }
        .is_ok()
        && health == WSC_SECURITY_PROVIDER_HEALTH_GOOD
}

/// Describe the registered antivirus products and the overall antivirus
/// health as one log line. Never fails; errors are included in the text.
#[must_use]
pub fn describe_antivirus_status() -> String {
    let mut out = String::from("AV status:");

    let mut health = WSC_SECURITY_PROVIDER_HEALTH_GOOD;
    // SAFETY: `health` is a valid out pointer for the duration of the call.
    match unsafe { WscGetSecurityProviderHealth(WSC_SECURITY_PROVIDER_ANTIVIRUS.0 as u32, &raw mut health) } {
        Ok(()) => {
            out.push_str(&format!(
                " overall={}{}",
                health_name(health),
                if health == WSC_SECURITY_PROVIDER_HEALTH_GOOD {
                    " (Outlook should not prompt)"
                } else {
                    " (Outlook may show the programmatic-access prompt)"
                }
            ));
        }
        Err(e) => out.push_str(&format!(" overall=unavailable ({e})")),
    }

    // SAFETY: standard COM activation of the Security Center product list.
    let list: windows::core::Result<IWSCProductList> =
        unsafe { CoCreateInstance(&WSCProductList, None, CLSCTX_INPROC_SERVER) };
    match list {
        Ok(list) => {
            // SAFETY: `list` is a valid interface for all calls below.
            unsafe {
                if let Err(e) = list.Initialize(WSC_SECURITY_PROVIDER_ANTIVIRUS) {
                    out.push_str(&format!("; product list init failed ({e})"));
                    return out;
                }
                let count = list.Count().unwrap_or(0);
                out.push_str(&format!("; products={count}"));
                for i in 0..u32::try_from(count).unwrap_or(0) {
                    let Ok(p) = list.get_Item(i) else { continue };
                    let name = p.ProductName().map(|b| b.to_string()).unwrap_or_else(|_| "?".into());
                    let state = match p.ProductState() {
                        Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_ON => "ON",
                        Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_OFF => "OFF",
                        Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_SNOOZED => "SNOOZED",
                        Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_EXPIRED => "EXPIRED",
                        _ => "?",
                    };
                    let sig = match p.SignatureStatus() {
                        Ok(s) if s == WSC_SECURITY_PRODUCT_UP_TO_DATE => "up-to-date",
                        Ok(_) => "OUT-OF-DATE",
                        Err(_) => "?",
                    };
                    out.push_str(&format!("; [{name} state={state} signatures={sig}]"));
                }
            }
        }
        Err(e) => out.push_str(&format!("; product list unavailable ({e})")),
    }
    out
}
//! Frames, experimental and opt-in. Devices keep small pictures of making apps' windows on the computer and send only
//! each picture's hash and how much the window changed, as `frame` events. They never count toward time.

use anyhow::Result;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use deadpool_postgres::GenericClient;
use serde_json::{json, Value};

use crate::api::device;
use crate::flags::{self, Flag};
use crate::util::Res;
use crate::St;

pub const MAX_APPS: usize = 50;
const MAX_APP_LEN: usize = 100;

pub struct Settings {
    pub on: bool,
    pub apps: Vec<String>,
}

pub async fn settings(c: &impl GenericClient, user_id: i64) -> Result<Settings> {
    let r = c.query_one("SELECT frames_on, frame_apps FROM users WHERE id = $1", &[&user_id]).await?;
    Ok(Settings { on: r.get(0), apps: r.get(1) })
}

/// Program names the way devices match them: lowercase, no `.exe`, spaces as dashes. Anything else is dropped.
pub fn clean_apps(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.split(['\n', ',']) {
        let lower = line.trim().to_lowercase().replace(' ', "-");
        let name = lower.strip_suffix(".exe").unwrap_or(&lower).to_string();
        let fine = !name.is_empty() && name.len() <= MAX_APP_LEN && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
        if fine && !out.contains(&name) && out.len() < MAX_APPS {
            out.push(name);
        }
    }
    out
}

/// Whether the person's devices should keep frames, and the apps they added. Off for everyone the flag leaves out.
pub async fn state(State(st): State<St>, h: HeaderMap) -> Res<Json<Value>> {
    let dev = device::auth(&st, &h).await?;
    let c = st.pool.get().await?;
    let r = c.query_one("SELECT frames_on, frame_apps, role FROM users WHERE id = $1", &[&dev.user_id]).await?;
    let allowed = flags::audience(&st.pool, Flag::Frames).await?.allows_role(r.get(2));
    let (on, apps): (bool, Vec<String>) = (r.get(0), r.get(1));
    Ok(Json(if allowed && on { json!({ "on": true, "apps": apps }) } else { json!({ "on": false }) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_are_cleaned_like_devices_match_them() {
        assert_eq!(clean_apps(" SolveSpace.exe \nClip Studio, krita\nkrita\n\nbad/name\n"), vec!["solvespace", "clip-studio", "krita"]);
        let many: String = (0..80).map(|i| format!("app{i}\n")).collect();
        assert_eq!(clean_apps(&many).len(), MAX_APPS);
        assert!(clean_apps(&"a".repeat(MAX_APP_LEN + 1)).is_empty());
    }
}

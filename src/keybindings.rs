use crate::error::{AppError, AppResult};
use crate::state::AppState;
use serde_json::{json, Map, Value};

const ACTIONS: &[(&str, &str, &str, &str)] = &[
    ("media_nav_prev", "media_viewer", "ArrowLeft", "←"),
    ("media_nav_next", "media_viewer", "ArrowRight", "→"),
    ("media_fullscreen", "media_viewer", "KeyF", "f"),
    ("fullscreen_zoom_in", "fullscreen_viewer", "KeyG", "g"),
    ("fullscreen_zoom_out", "fullscreen_viewer", "KeyH", "h"),
    ("fullscreen_move_up", "fullscreen_viewer", "ArrowUp", "↑"),
    (
        "fullscreen_move_down",
        "fullscreen_viewer",
        "ArrowDown",
        "↓",
    ),
    (
        "fullscreen_move_left",
        "fullscreen_viewer",
        "ArrowLeft",
        "←",
    ),
    (
        "fullscreen_move_right",
        "fullscreen_viewer",
        "ArrowRight",
        "→",
    ),
    ("gallery_nav_up", "gallery_nav", "ArrowUp", "↑"),
    ("gallery_nav_down", "gallery_nav", "ArrowDown", "↓"),
    ("gallery_nav_left", "gallery_nav", "ArrowLeft", "←"),
    ("gallery_nav_right", "gallery_nav", "ArrowRight", "→"),
    ("tag_suggestion_prev", "tag_autocomplete", "ArrowUp", "↑"),
    ("tag_suggestion_next", "tag_autocomplete", "ArrowDown", "↓"),
];

const DISALLOWED: &[&str] = &[
    "Tab",
    "Enter",
    "NumpadEnter",
    "Escape",
    "CapsLock",
    "ContextMenu",
];

pub fn actions() -> Vec<Value> {
    ACTIONS
        .iter()
        .map(|(id, context, code, key)| {
            json!({
                "id": id,
                "context": context,
                "label_key": format!("admin.keybindings.actions.{id}"),
                "default": { "code": code, "key": key }
            })
        })
        .collect()
}

fn defaults() -> Map<String, Value> {
    ACTIONS
        .iter()
        .map(|(id, _context, code, key)| ((*id).to_owned(), json!({ "code": code, "key": key })))
        .collect()
}

pub async fn stored(state: &AppState) -> Map<String, Value> {
    state
        .inner
        .settings
        .read()
        .await
        .extra
        .get("keybindings")
        .and_then(|value| value.get("bindings"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub async fn merged(state: &AppState) -> Map<String, Value> {
    let mut result = defaults();
    for (id, binding) in stored(state).await {
        result.insert(id, binding);
    }
    result
}

/// Validate a partial binding update and return the full merged map.
pub fn validate_update(update: &Value) -> AppResult<Map<String, Value>> {
    let mut result = defaults();
    for (id, binding) in stored_from(update) {
        let context = context_of(&id)?;
        let code = binding["code"].as_str().unwrap_or_default();
        if DISALLOWED.contains(&code) {
            return Err(AppError::BadRequest(format!("disallowed:{code}")));
        }
        let key = binding["key"].as_str().unwrap_or_default();
        if key.is_empty() {
            return Err(AppError::BadRequest("Key is required".into()));
        }
        if key.len() > 32 || key.chars().any(|ch| matches!(ch, '<' | '>' | '&')) {
            return Err(AppError::BadRequest("Invalid key label".into()));
        }
        let _ = context;
        result.insert(id, json!({ "code": code, "key": key }));
    }

    for (index, (id, context, _, _)) in ACTIONS.iter().enumerate() {
        for (other_id, other_context, _, _) in &ACTIONS[index + 1..] {
            if context == other_context
                && result[*id]["code"] == result[*other_id]["code"]
                && result[*id]["code"].is_string()
            {
                return Err(AppError::Conflict(
                    json!({
                        "error": "conflict",
                        "action": id,
                        "conflicts_with": other_id
                    })
                    .to_string(),
                ));
            }
        }
    }
    Ok(result)
}

fn stored_from(update: &Value) -> Map<String, Value> {
    update
        .get("bindings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn context_of(id: &str) -> AppResult<&'static str> {
    ACTIONS
        .iter()
        .find(|(action_id, ..)| *action_id == id)
        .map(|(_, context, ..)| *context)
        .ok_or_else(|| AppError::BadRequest(format!("Unknown action: {id}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_has_all_default_actions() {
        assert_eq!(actions().len(), 15);
        assert!(actions()
            .iter()
            .any(|action| action["id"] == "media_nav_prev"));
    }

    #[test]
    fn rejects_disallowed_and_conflicting_codes() {
        let disallowed =
            json!({ "bindings": { "media_nav_prev": { "code": "Tab", "key": "Tab" } } });
        assert!(validate_update(&disallowed).is_err());
        let script = json!({ "bindings": { "media_nav_prev": { "code": "KeyA", "key": "</script><img src=x onerror=1>" } } });
        assert!(validate_update(&script).is_err());

        let conflict = json!({ "bindings": {
            "media_nav_next": { "code": "ArrowLeft", "key": "←" }
        }});
        let error = validate_update(&conflict).unwrap_err();
        assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
        let detail: Value = serde_json::from_str(&error.detail()).unwrap();
        assert_eq!(detail["conflicts_with"], "media_nav_next");
        assert_eq!(detail["action"], "media_nav_prev");
    }
}

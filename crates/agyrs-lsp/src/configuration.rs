use crate::types::{LspDetectedServer, LspLanguage};
use serde_json::{Value, json};

pub(crate) fn initialization_options(detected: &LspDetectedServer) -> Option<Value> {
    if detected.language != LspLanguage::TypeScript {
        return None;
    }
    // typescript-language-server passes this option to tsserver at spawn time.
    let mut options = json!({"disableAutomaticTypingAcquisition": true});
    if let Some(tsserver) = &detected.tsserver_path {
        options["tsserver"] = json!({"path": tsserver.to_string_lossy()});
    }
    Some(options)
}

pub(crate) fn workspace_settings(language: LspLanguage) -> Value {
    match language {
        LspLanguage::TypeScript => json!({
            // Native TypeScript consults js/ts first, then the legacy language sections.
            "js/ts": {"tsserver": {"automaticTypeAcquisition": {"enabled": false}}},
            "typescript": {"disableAutomaticTypeAcquisition": true},
            "javascript": {"disableAutomaticTypeAcquisition": true}
        }),
        LspLanguage::Rust => json!({"rust-analyzer": {"check": {"command": "check"}}}),
        LspLanguage::Python => json!({
            "python": {"analysis": {"diagnosticMode": "openFilesOnly"}},
            "basedpyright": {"analysis": {"diagnosticMode": "openFilesOnly"}}
        }),
        LspLanguage::Go => json!({"gopls": {"directoryFilters": ["-**/node_modules"]}}),
        LspLanguage::Cpp => json!({"clangd": {"fallbackFlags": []}}),
    }
}

pub(crate) fn workspace_configuration(language: LspLanguage, params: &Value) -> Vec<Value> {
    let settings = workspace_settings(language);
    let Some(items) = params["items"].as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| match item.get("section") {
            None | Some(Value::Null) => settings.clone(),
            Some(Value::String(section)) if section.is_empty() => settings.clone(),
            Some(Value::String(section)) => section
                .split('.')
                .try_fold(&settings, |node, key| node.get(key))
                .cloned()
                .unwrap_or(Value::Null),
            _ => Value::Null,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_and_node_typescript_disable_ata_without_losing_the_server_path() {
        let items = json!({"items": [
            {"section": "js/ts"}, {"section": "typescript"}, {"section": "javascript"},
            {"section": "editor"}, {"section": "js/ts.tsserver.automaticTypeAcquisition.enabled"},
            {}, {"section": "rust-analyzer"}
        ]});
        let settings = workspace_configuration(LspLanguage::TypeScript, &items);
        assert_eq!(settings.len(), 7);
        assert_eq!(
            settings[0]["tsserver"]["automaticTypeAcquisition"]["enabled"],
            false
        );
        assert_eq!(settings[1]["disableAutomaticTypeAcquisition"], true);
        assert_eq!(settings[2], settings[1]);
        assert_eq!(settings[3], Value::Null);
        assert_eq!(settings[4], false);
        assert_eq!(settings[5]["js/ts"], settings[0]);
        assert_eq!(settings[6], Value::Null);

        let detected = LspDetectedServer {
            language: LspLanguage::TypeScript,
            server_name: "typescript-language-server".into(),
            program: "node.exe".into(),
            project_root: std::env::temp_dir(),
            args: Vec::new(),
            unwrapped_shim: None,
            tsserver_path: Some("C:/typescript/tsserver.js".into()),
        };
        let init = crate::client_ready::build_initialize_params(&detected, "file:///C:/project");
        let options = &init["initializationOptions"];
        assert_eq!(options["disableAutomaticTypingAcquisition"], true);
        assert_eq!(options["tsserver"]["path"], "C:/typescript/tsserver.js");
        let rust = workspace_configuration(LspLanguage::Rust, &items);
        assert_eq!(rust[0], Value::Null);
        assert_eq!(rust[6]["check"]["command"], "check");
    }
}

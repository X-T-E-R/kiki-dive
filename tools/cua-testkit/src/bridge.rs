//! Direct re-exports of the production `cua-a11y` Win32 host adapters.
//!
//! `deskdive::desktop::win32` directly implements `UiaValueBackend`,
//! `UiaClickBackend`, and `WindowCaptureExtensions` on `Win32AutomationHost`
//! and `WgcDxgiCaptureHost`, so `cua-testkit` needs no forwarding wrappers.

pub use cua_a11y::win32_host::{
    WgcDxgiCaptureHost as A11yCaptureExtensions, Win32AutomationHost as ProviderBridge, automation_id_of,
    class_name_of, find_button_named, find_edit, is_edit_control,
};

#[cfg(test)]
mod tests {
    use super::*;
    use cua_a11y::{ElementData, Role};
    use serde_json::json;

    fn element(role: Role, name: Option<&str>, class_name: Option<&str>) -> ElementData {
        let mut element = ElementData::for_role(role);
        element.name = name.map(str::to_owned);
        if let Some(class_name) = class_name {
            element.raw.insert("class_name".to_owned(), json!(class_name));
        }
        element
    }

    #[test]
    fn edit_detection_accepts_uia_text_roles_and_native_classes() {
        let text_field = element(Role::TextField, None, None);
        let text_area = element(Role::TextArea, None, None);
        let native_edit = element(Role::Unknown, None, Some("Edit"));
        let richedit = element(Role::Unknown, None, Some("RICHEDIT50W"));
        let button = element(Role::Button, Some("Save Form"), Some("Button"));
        assert!(is_edit_control(&text_field));
        assert!(is_edit_control(&text_area));
        assert!(is_edit_control(&native_edit));
        assert!(is_edit_control(&richedit));
        assert!(!is_edit_control(&button));
    }

    #[test]
    fn named_button_lookup_prefers_button_role_and_falls_back_to_name() {
        let label = element(Role::StaticText, Some("Save Form"), None);
        let button = element(Role::Button, Some("Save Form"), Some("Button"));
        let other = element(Role::Button, Some("Cancel"), Some("Button"));
        let controls = vec![label, button, other];
        let found = find_button_named(&controls, "Save Form").map(|element| element.role);
        assert_eq!(found, Some(Role::Button));
        let only_label = vec![element(Role::StaticText, Some("Save Form"), None)];
        assert!(find_button_named(&only_label, "Save Form").is_some());
        assert!(find_button_named(&controls, "Missing").is_none());
    }

    #[test]
    fn class_and_automation_id_are_read_from_raw() {
        let mut edit = element(Role::TextField, None, Some("Edit"));
        edit.raw.insert("automation_id".to_owned(), json!("1001"));
        assert_eq!(class_name_of(&edit).as_deref(), Some("Edit"));
        assert_eq!(automation_id_of(&edit).as_deref(), Some("1001"));
        edit.raw.remove("class_name");
        assert_eq!(class_name_of(&edit), None);
    }
}

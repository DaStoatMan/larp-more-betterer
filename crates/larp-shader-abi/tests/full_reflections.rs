use larp_shader_abi::{file_rules::FileRules, pack_alias, switch_values};

#[test]
fn full_reflections_preserves_translation_switches_and_pack_profile() {
    let files = FileRules::default();
    let identity = |detail: Option<&str>, flm3: Option<&str>| {
        let var = |name: &str| match name {
            "LARP_FULL_REFLECTIONS" => detail.map(Into::into),
            "LARP_FLM3" => flm3.map(Into::into),
            _ => None,
        };
        (switch_values(var), pack_alias::profile(var, &files))
    };
    let stock = identity(None, None);
    let custom = identity(None, Some("0"));
    assert_ne!(stock.0, custom.0);
    assert_ne!(stock.1, custom.1);
    for detail in ["0", "1", "off", "on"] {
        assert_eq!(identity(Some(detail), None), stock);
        assert_eq!(identity(Some(detail), Some("0")), custom);
    }
}

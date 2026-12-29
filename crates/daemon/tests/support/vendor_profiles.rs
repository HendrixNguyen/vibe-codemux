// Keep built-in harness IDs while resolving them to a missing, checkout-relative file.
pub fn missing_vendor_profiles(excluded: &[&str]) -> String {
    core_protocol::default_profiles()
        .keys()
        .filter(|id| !excluded.contains(&id.as_str()))
        .map(|id| format!(
            "[harnesses.{id}]\nbinary = './missing-fixture-vendor.exe'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ))
        .collect()
}

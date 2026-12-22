//! Not a test of its own: tests/integration.sh runs it to write an MTJ fixture
//! with the pinned upstream writer. It is a test binary so that the Nix build
//! has it without compiling anything twice.
#[test]
#[ignore = "helper for tests/integration.sh"]
fn generate_recording() {
    let path = |name| std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set"));
    let source = telemetry::open(path("RECORDING_SOURCE")).expect("open the source recording");
    telemetry_format::write_telemetry(source.as_ref(), path("RECORDING_OUTPUT"))
        .expect("write the .telemetry recording");
}

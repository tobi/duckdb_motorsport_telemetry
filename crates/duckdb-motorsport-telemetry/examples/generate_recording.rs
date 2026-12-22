//! Writes the MTJ fixture of tests/integration.sh with the pinned upstream
//! writer, from RECORDING_SOURCE to RECORDING_OUTPUT. As an example it builds on
//! the release build's dependencies; tests/generate_recording.rs runs the same
//! code where Nix has built the test binaries.
pub fn main() {
    let path = |name| std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set"));
    let source = telemetry::open(path("RECORDING_SOURCE")).expect("open the source recording");
    telemetry_format::write_telemetry(source.as_ref(), path("RECORDING_OUTPUT"))
        .expect("write the .telemetry recording");
}

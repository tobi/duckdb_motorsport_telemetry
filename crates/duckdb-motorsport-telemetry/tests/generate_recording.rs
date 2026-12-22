//! Not a test of its own: tests/integration.sh runs it to write an MTJ fixture.
//! It is a test binary so that the Nix build has it without compiling anything
//! twice; the code is examples/generate_recording.rs.
#[path = "../examples/generate_recording.rs"]
mod example;

#[test]
#[ignore = "helper for tests/integration.sh"]
fn generate_recording() {
    example::main();
}

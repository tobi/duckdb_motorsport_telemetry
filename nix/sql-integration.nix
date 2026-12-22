# tests/integration.sh against the packaged extension in DuckDB.
{
  lib,
  runCommand,
  jq,
  python3,
  duckdb,
  extension,
  fixtures,
  # baseline's test executables of the crate, for the recording helper.
  testBinaries,
}:
runCommand "sql-integration"
  {
    nativeBuildInputs = [
      duckdb
      jq
      python3
    ];
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../scripts/telemetry_stats.py
        ../tests/integration.sh
      ];
    };
    TELEMETRY_FIXTURES = fixtures;
  }
  ''
    export HOME="$TMPDIR"
    helper=$(jq -r 'to_entries[] | select(.value.name == "generate_recording") | .key' ${testBinaries}/tests.json)
    cd "$src"
    DUCKDB=${lib.getExe duckdb} \
      EXTENSION=${extension}/motorsport_telemetry.duckdb_extension \
      RECORDING_HELPER=${testBinaries}/tests/"$helper" \
      bash tests/integration.sh
    touch "$out"
  ''

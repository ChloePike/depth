// Generates the types from depth.proto; protox parses it, so no protoc is needed.
fn main() {
    println!("cargo:rerun-if-changed=depth.proto");
    let fds = protox::compile(["depth.proto"], ["."]).unwrap();
    prost_build::Config::new()
        .type_attribute(".", "#[derive(serde::Serialize)]")
        .type_attribute(".depth.Record.ev", "#[serde(rename_all = \"snake_case\")]")
        .field_attribute(".depth.Record.ex", "#[serde(serialize_with = \"crate::ex_name\")]")
        .field_attribute(".depth.Record.market", "#[serde(serialize_with = \"crate::market_name\")]")
        .field_attribute(".depth.Symbol.ex", "#[serde(serialize_with = \"crate::ex_name\")]")
        .field_attribute(".depth.Symbol.market", "#[serde(serialize_with = \"crate::market_name\")]")
        .compile_fds(fds)
        .unwrap();
}

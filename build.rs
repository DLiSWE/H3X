// Generates src/protocol/h3x.rs from proto/h3x.proto.
//
// The generated file is checked in, so the crate's sources are complete
// without running this; it is regenerated whenever the .proto changes.
fn main() {
    println!("cargo:rerun-if-changed=proto/h3x.proto");

    // Use a vendored protoc so nothing needs to be installed.
    let protoc = protoc_bin_vendored::protoc_bin_path().expect("vendored protoc");

    prost_build::Config::new()
        .protoc_executable(protoc)
        .out_dir("src/protocol")
        .compile_protos(&["proto/h3x.proto"], &["proto"])
        .expect("prost build failed");
}

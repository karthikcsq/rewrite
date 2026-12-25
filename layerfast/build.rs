fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    let files = protox::compile(["proto/diff.proto", "proto/content.proto", "proto/leases.proto"], ["proto"])?;
    tonic_prost_build::configure()
        .include_file("proto.rs")
        .bytes(".containerd.services.content.v1")
        .compile_fds(files)?;
    Ok(())
}

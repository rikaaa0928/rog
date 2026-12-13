fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config = tonic_prost_build::Config::new();
    config.bytes([
        ".moe.rikaaa0928.rog.StreamReq",
        ".moe.rikaaa0928.rog.StreamRes",
        ".moe.rikaaa0928.rog.UdpReq",
        ".moe.rikaaa0928.rog.UdpRes",
        ".moe.rikaaa0928.rev_rog.RevStreamReq",
        ".moe.rikaaa0928.rev_rog.RevStreamRes",
        ".moe.rikaaa0928.rev_rog.RevUdpReq",
        ".moe.rikaaa0928.rev_rog.RevUdpRes",
    ]);
    tonic_prost_build::configure().compile_with_config(
        config,
        &["proto/rog.proto", "proto/rog_reverse.proto"],
        &["proto"],
    )?;
    Ok(())
}

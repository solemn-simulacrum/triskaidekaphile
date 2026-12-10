fn main() {
    // Only `Connect`'s client is used; a server would pull in tonic's
    // router and server stack for nothing. Without transport codegen too:
    // its `NixRemoteClient::connect` constructor collides with the
    // `Connect` rpc's method, and src/worker/grpc.rs makes its own channel.
    tonic_prost_build::configure()
        .build_server(false)
        .build_transport(false)
        .compile_protos(&["proto/nix_remote.proto"], &["proto"])
        .expect("compiling proto/nix_remote.proto (is protoc on PATH? see flake.nix)");
}

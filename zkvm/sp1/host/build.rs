use sp1_build::{BuildArgs, build_program_with_args};

fn main() {
    let args = BuildArgs {
        ignore_rust_version: true,
        ..Default::default()
    };
    build_program_with_args("../guest", args);
}

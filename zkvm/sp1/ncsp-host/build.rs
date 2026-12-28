use sp1_build::{BuildArgs, build_program_with_args};

use std::{env, path::PathBuf};

fn main() {
    // Panic locations are part of the guest ELF and therefore of its verification key.
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("resolve the neo-rs checkout");
    let cargo = PathBuf::from(env::var_os("CARGO_HOME").expect("Cargo sets CARGO_HOME"))
        .canonicalize()
        .expect("resolve CARGO_HOME");
    println!("cargo:rerun-if-env-changed=CARGO_HOME");
    for program in ["../ncsp-guest", "../ncsp-shard-guest"] {
        build_program_with_args(
            program,
            BuildArgs {
                ignore_rust_version: true,
                locked: true,
                rustflags: vec![
                    // Drop checkout-specific codegen unit names from the ELF symbol table.
                    "-Cstrip=symbols".into(),
                    format!("--remap-path-prefix={}=/neo-rs", repo.display()),
                    format!("--remap-path-prefix={}=/cargo", cargo.display()),
                ],
                ..Default::default()
            },
        );
    }
}

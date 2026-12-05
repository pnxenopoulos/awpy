use std::{env, ffi::OsString, io::ErrorKind, path::Path, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build_docs.py");
    // Maturin places the Python package at the workspace root in the sdist.
    let stub = ["python/awpy/_awpy.pyi", "../../python/awpy/_awpy.pyi"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("could not find the awpy extension stub");
    println!("cargo:rerun-if-changed={stub}");
    println!("cargo:rerun-if-env-changed=PYO3_PYTHON");
    // A cross build needs a host interpreter to read the stub.
    let configured =
        env::var_os("PYO3_PYTHON").filter(|_| env::var_os("HOST") == env::var_os("TARGET"));
    let defaults = if cfg!(windows) {
        ["python", "python3"]
    } else {
        ["python3", "python"]
    };
    for python in configured.into_iter().chain(defaults.map(OsString::from)) {
        match Command::new(&python)
            .args(["-I", "build_docs.py", stub])
            .status()
        {
            Ok(status) => {
                assert!(status.success(), "build_docs.py failed with {status}");
                return;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => panic!("could not run {python:?}: {error}"),
        }
    }
    panic!("a host Python 3 interpreter is required to read _awpy.pyi");
}

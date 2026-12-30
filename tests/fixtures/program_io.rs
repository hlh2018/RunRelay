use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::PathBuf;

fn main() {
    // Environment lookup ignores case on Windows. Check the actual spellings.
    let vars: BTreeMap<OsString, OsString> = env::vars_os().collect();
    for stale in [
        "RUNRELAY_JOB_ID",
        "RUNRELAY_INPUT_FILE",
        "RUNRELAY_OUTPUT_FILE",
    ] {
        assert!(!vars.contains_key(OsStr::new(stale)));
    }
    let get = |key: &str| &vars[OsStr::new(key)];
    assert_eq!(get("runrelay_io_version"), "1");
    let id = get("runrelay_job_id");
    let inputs = PathBuf::from(get("runrelay_input_dir"));
    let outputs = PathBuf::from(get("runrelay_output_dir"));
    assert!(inputs.is_absolute() && inputs.is_dir());
    assert!(outputs.is_absolute() && outputs.is_dir());
    let input = env::var_os("runrelay_input_file").map(PathBuf::from);
    let output = env::var_os("runrelay_output_file").map(PathBuf::from);
    match id.to_str().unwrap() {
        "io" => {
            let source = PathBuf::from(get("runrelay_input_file"));
            let dest = PathBuf::from(get("runrelay_output_file"));
            assert_eq!(source, inputs.join("sample.txt"));
            assert_eq!(dest, outputs.join("answer.json"));
            fs::copy(source, dest).unwrap();
        }
        "io-many" => {
            assert_eq!(input, None);
            assert_eq!(output, None);
            fs::copy(inputs.join("sample.txt"), outputs.join("first.txt")).unwrap();
            fs::copy(inputs.join("second.txt"), outputs.join("other.txt")).unwrap();
        }
        "io-config" => {
            assert_eq!(input, None);
            assert!(inputs.join("config.json").is_file());
            let dest = output.unwrap();
            assert_eq!(dest, outputs.join("nested").join("answer.json"));
            fs::create_dir(dest.parent().unwrap()).unwrap();
            fs::copy(inputs.join("sample.txt"), dest).unwrap();
        }
        "io-empty" => {
            assert_eq!(input, None);
            assert_eq!(output, None);
            assert_eq!(fs::read_dir(inputs).unwrap().count(), 0);
        }
        _ => panic!("unexpected test case"),
    }
}

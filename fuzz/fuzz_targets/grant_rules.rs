//! The rules of a grant as people write them, or whoever may change a manifest:
//! never panic, write what was read as it was, and mean the same to giong and to
//! the reader of `giong sandbox check`, which is another.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../giong-cli/src/grant_rules.rs"]
mod cli;

fuzz_target!(|text: &str| {
    match (giong::fuzzing::grant_rules(text), cli::parse(text)) {
        (Ok(rules), Ok(theirs)) => {
            assert_eq!(rules.len(), theirs.len());
            for ((line, written), theirs) in rules.iter().zip(theirs) {
                assert_eq!(*line, theirs.line as usize);
                let again = cli::parse(written).unwrap();
                assert_eq!(again.len(), 1);
                assert_eq!(again[0].rule, theirs.rule, "{written:?}");
            }
        }
        (Err(line), Err((theirs, _))) => assert_eq!(line, theirs as usize),
        (giong, cli) => panic!("giong: {giong:?}\ngiong-cli: {cli:?}"),
    }
});

//! Byte budget for the instructions an agent client loads (issue #13).
//! Only the committed root AGENTS.md is read. The personal file is
//! synthetic, so no real home directory is touched.

/// Budget for the complete root file, generated text included.
const ROOT_BUDGET: usize = 12_000;
/// Size of the synthetic personal instructions file.
const PERSONAL: usize = 12 * 1024;
/// Combined input a client may load before it truncates or warns.
const COMBINED_BUDGET: usize = 32 * 1024;
const SEPARATOR: &str = "\n\n";

const ROOT: &str = include_str!("../AGENTS.md");

/// How a client joins instruction files: each one under a header naming
/// its source path, separated by a blank line.
fn compose(files: &[(&str, &str)]) -> String {
    files
        .iter()
        .map(|(path, body)| format!("# Instructions from {path}\n\n{body}"))
        .collect::<Vec<_>>()
        .join(SEPARATOR)
}

fn fits(files: &[(&str, &str)]) -> bool {
    compose(files).len() <= COMBINED_BUDGET
}

// A deep, realistic path so the header is not understated.
const PERSONAL_PATH: &str = "/Users/someone-with-a-long-name/.config/agents/AGENTS.md";
const ROOT_PATH: &str = "/Users/someone-with-a-long-name/workspace/work/dev/agent-tasks/AGENTS.md";

#[test]
fn root_instructions_stay_within_the_byte_budget() {
    assert!(
        ROOT.len() <= ROOT_BUDGET,
        "AGENTS.md is {} B, over the {ROOT_BUDGET} B budget (issue #13). Trim project text or record an owner-approved exception",
        ROOT.len()
    );
}

#[test]
fn a_full_personal_file_and_the_root_fit_the_combined_budget() {
    let personal = "p".repeat(PERSONAL);
    let files = [(PERSONAL_PATH, personal.as_str()), (ROOT_PATH, ROOT)];
    assert!(
        fits(&files),
        "personal {PERSONAL} B plus AGENTS.md {} B compose to {} B, over {COMBINED_BUDGET} B",
        ROOT.len(),
        compose(&files).len()
    );
}

#[test]
fn an_oversized_composition_is_detected() {
    let personal = "p".repeat(PERSONAL);
    // A root that alone would exceed what is left after the personal file.
    let oversized = "r".repeat(COMBINED_BUDGET - PERSONAL);
    assert!(!fits(&[
        (PERSONAL_PATH, personal.as_str()),
        (ROOT_PATH, oversized.as_str())
    ]));
    // The boundary is exact: one byte over the budget is detected.
    let base = compose(&[(PERSONAL_PATH, personal.as_str()), (ROOT_PATH, "")]).len();
    let at_limit = "r".repeat(COMBINED_BUDGET - base);
    assert!(fits(&[
        (PERSONAL_PATH, personal.as_str()),
        (ROOT_PATH, &at_limit)
    ]));
    let over = "r".repeat(COMBINED_BUDGET - base + 1);
    assert!(!fits(&[
        (PERSONAL_PATH, personal.as_str()),
        (ROOT_PATH, &over)
    ]));
}

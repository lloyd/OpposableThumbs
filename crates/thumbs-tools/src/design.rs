//! Edit designs (`[builtins] edit`): which edit tool a session gets, and the
//! `read` that goes with it.  Lines and anchors need a `read` that labels
//! lines; a patch reads files as they are.

use std::sync::Arc;

use thumbs_core::{EditMode, Tool};

use crate::edit_anchor::EditAnchor;
use crate::edit_lines::EditLines;
use crate::numbered::{LineStyle, NumberedRead};
use crate::patch::ApplyPatch;

/// Every tool that changes a file's text, by name, so trace readers can
/// tell an edit from a look.
pub const FILE_TOOLS: [&str; 5] = ["write", "edit", "edit_lines", "edit_anchor", "apply_patch"];

/// The `read` an edit design needs, when it isn't the plain one.
pub fn read_for(mode: EditMode) -> Option<Arc<dyn Tool>> {
    let style = match mode {
        EditMode::Lines => LineStyle::Numbers,
        EditMode::Anchor => LineStyle::Anchors,
        _ => return None,
    };
    Some(Arc::new(NumberedRead { style }))
}

/// The edit tool for a design, when it isn't `edit`.
pub fn edit_for(mode: EditMode) -> Option<Arc<dyn Tool>> {
    match mode {
        EditMode::Lines => Some(Arc::new(EditLines)),
        EditMode::Anchor => Some(Arc::new(EditAnchor)),
        EditMode::Patch => Some(Arc::new(ApplyPatch)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi_tools_with;
    use thumbs_core::Builtins;

    fn names(mode: EditMode) -> Vec<String> {
        let b = Builtins {
            edit: mode,
            ..Default::default()
        };
        pi_tools_with(&b).iter().map(|t| t.spec().name).collect()
    }

    #[test]
    fn each_design_swaps_the_edit_tool_and_keeps_four() {
        assert_eq!(names(EditMode::Lenient), ["read", "write", "edit", "bash"]);
        assert_eq!(
            names(EditMode::Lines),
            ["read", "write", "edit_lines", "bash"]
        );
        assert_eq!(
            names(EditMode::Anchor),
            ["read", "write", "edit_anchor", "bash"]
        );
        assert_eq!(
            names(EditMode::Patch),
            ["read", "write", "apply_patch", "bash"]
        );
        for mode in [EditMode::Lines, EditMode::Anchor, EditMode::Patch] {
            for name in names(mode) {
                assert!(
                    FILE_TOOLS.contains(&name.as_str())
                        || ["read", "bash"].contains(&name.as_str())
                );
            }
        }
    }

    #[test]
    fn labelled_reads_say_which_edit_tool_to_feed() {
        let lines = read_for(EditMode::Lines).unwrap().spec();
        assert!(lines.description.contains("edit_lines"));
        let anchors = read_for(EditMode::Anchor).unwrap().spec();
        assert!(anchors.description.contains("edit_anchor"));
        assert!(read_for(EditMode::Patch).is_none());
        for mode in [EditMode::Lines, EditMode::Anchor, EditMode::Patch] {
            let spec = edit_for(mode).unwrap().spec();
            assert!(spec.description.len() > 200, "{}", spec.name);
            assert_eq!(spec.input_schema["type"], "object");
        }
    }
}

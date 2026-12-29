//! Text layouts the retained-record cell decoder reads.

use arrow::array::{StringArray, StringViewArray};

use super::audit_cell_text;

/// A `Utf8` column and the `Utf8View` column a SQL `CAST(... AS VARCHAR)`
/// plans as both decode to their text, and a null cell to `None`.
///
/// # Panics
/// Panics when either layout is rejected or decodes to other text.
#[test]
fn text_cells_decode_from_both_string_layouts() {
    let plain = StringArray::from(vec![Some("plain"), None]);
    let view = StringViewArray::from(vec![Some("view"), None]);
    for (column, text) in [
        (&plain as &dyn arrow::array::Array, "plain"),
        (&view, "view"),
    ] {
        assert_eq!(
            audit_cell_text(column, 0).expect("text decodes"),
            Some(text.to_owned())
        );
        assert_eq!(audit_cell_text(column, 1).expect("null decodes"), None);
    }
}

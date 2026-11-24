//! Source-library dtype spellings normalized to the canonical Wyrd dtype.
//!
//! pandas, polars, pyarrow, `NumPy` and Torch each spell a column type their
//! own way. This is the one table that maps those spellings onto the
//! canonical dtype grammar `wyrd_spec::card::field::is_canonical_dtype`
//! accepts. It is pure string work: the caller reads the spelling from its
//! own framework object.

use std::borrow::Cow;

use wyrd_spec::error::WyrdError;

/// Normalize a source-library dtype token to the canonical Wyrd Arrow string.
///
/// # Errors
/// Returns `WYRD_DATA_400_UNKNOWN_DATA_TYPE` when the token is not in the
/// locked dtype table.
pub fn normalize_dtype(source: &str, value: &str) -> Result<String, WyrdError> {
    let source = source.trim().to_ascii_lowercase();
    let value = normalize_token(value);
    match source.as_str() {
        "pandas" => normalize_pandas_dtype(&value),
        "polars" => normalize_polars_dtype(&value),
        "pyarrow" | "arrow" | "parquet" => normalize_pyarrow_dtype(&value),
        "numpy" => normalize_numpy_dtype(&value),
        "torch" => normalize_torch_dtype(&value),
        _ => Err(unknown_dtype(&source, &value)),
    }
}

fn normalize_pandas_dtype(value: &str) -> Result<String, WyrdError> {
    let value = value.to_ascii_lowercase();
    match value.as_str() {
        "int8" | "int16" | "int32" | "int64" | "uint8" | "uint16" | "uint32" | "uint64"
        | "float16" | "float32" | "float64" | "bool" => Ok(value),
        "object" | "string[python]" | "string[pyarrow]" => Ok("utf8".to_string()),
        "category" => Ok("dictionary<int32, utf8>".to_string()),
        "datetime64[ns]" => Ok("timestamp[ns]".to_string()),
        "datetime64[ns,utc]" => Ok("timestamp[ns, tz=UTC]".to_string()),
        "timedelta64[ns]" => Ok("duration[ns]".to_string()),
        _ => Err(unknown_dtype("pandas", &value)),
    }
}

fn normalize_polars_dtype(value: &str) -> Result<String, WyrdError> {
    let lower = value.to_ascii_lowercase();
    match value {
        "Int8" | "Int16" | "Int32" | "Int64" | "UInt8" | "UInt16" | "UInt32" | "UInt64"
        | "Float32" | "Float64" => return Ok(lower),
        "Boolean" => return Ok("bool".to_string()),
        "Utf8" | "String" => return Ok("utf8".to_string()),
        "Categorical" => return Ok("dictionary<int32, utf8>".to_string()),
        "Date" => return Ok("date32".to_string()),
        _ => {}
    }

    if let Some((unit, timezone)) = parse_polars_datetime(value) {
        return Ok(match timezone {
            Some(timezone) => format!("timestamp[{unit}, tz={timezone}]"),
            None => format!("timestamp[{unit}]"),
        });
    }
    if let Some(unit) = parse_call_one_arg(value, "Duration") {
        return Ok(format!("duration[{unit}]"));
    }
    if let Some(inner) = parse_call_one_arg(value, "List") {
        return Ok(format!("list<{}>", normalize_polars_dtype(&inner)?));
    }
    if let Some(fields) = parse_wrapped(value, "Struct", '(', ')') {
        return normalize_struct_fields(fields, "polars");
    }
    Err(unknown_dtype("polars", value))
}

fn normalize_pyarrow_dtype(value: &str) -> Result<String, WyrdError> {
    let lower = value.to_ascii_lowercase();
    match lower.as_str() {
        "int8" | "int8type" => Ok("int8".to_string()),
        "int16" | "int16type" => Ok("int16".to_string()),
        "int32" | "int32type" => Ok("int32".to_string()),
        "int64" | "int64type" => Ok("int64".to_string()),
        "uint8" | "uint8type" => Ok("uint8".to_string()),
        "uint16" | "uint16type" => Ok("uint16".to_string()),
        "uint32" | "uint32type" => Ok("uint32".to_string()),
        "uint64" | "uint64type" => Ok("uint64".to_string()),
        "float16" | "float16type" => Ok("float16".to_string()),
        "float32" | "float32type" => Ok("float32".to_string()),
        "float64" | "double" | "float64type" => Ok("float64".to_string()),
        "bool" | "booltype" => Ok("bool".to_string()),
        "string" | "utf8" | "utf8type" | "large_string" | "largestringtype" | "string_view"
        | "utf8viewtype" => Ok("utf8".to_string()),
        "binary" | "binarytype" | "large_binary" | "largebinarytype" => Ok("binary".to_string()),
        "date32" | "date32[day]" | "date32type" => Ok("date32".to_string()),
        "date64" | "date64[ms]" | "date64type" => Ok("date64".to_string()),
        _ if lower.starts_with("timestamp[") => normalize_arrow_timestamp(value),
        _ if lower.starts_with("timestamp(") => normalize_arrow_timestamp_call(value),
        _ if lower.starts_with("dictionary<") => normalize_arrow_dictionary(value),
        _ if lower.starts_with("dictionarytype(") => normalize_arrow_dictionary_call(value),
        _ if lower.starts_with("list<") || lower.starts_with("large_list<") => {
            normalize_arrow_list(value)
        }
        _ if lower.starts_with("listtype(") || lower.starts_with("largelisttype(") => {
            normalize_arrow_list_call(value)
        }
        _ if lower.starts_with("struct<") => normalize_arrow_struct(value),
        _ if lower.starts_with("structtype(") => normalize_arrow_struct_call(value),
        _ => Err(unknown_dtype("pyarrow", value)),
    }
}

fn normalize_numpy_dtype(value: &str) -> Result<String, WyrdError> {
    match value {
        "int8" | "int16" | "int32" | "int64" | "uint8" | "uint16" | "uint32" | "uint64"
        | "float16" | "float32" | "float64" => Ok(value.to_string()),
        "bool_" | "bool" => Ok("bool".to_string()),
        "bytes_" | "bytes" => Ok("binary".to_string()),
        "str_" | "str" => Ok("utf8".to_string()),
        _ if value.starts_with("|S") => Ok("binary".to_string()),
        // NumPy spells Unicode `U` and unsigned integers `u`, so case matters.
        _ if ["<U", ">U", "|U"]
            .iter()
            .any(|prefix| value.starts_with(prefix)) =>
        {
            Ok("utf8".to_string())
        }
        _ if value.starts_with("datetime64[") && value.ends_with(']') => {
            let unit = &value["datetime64[".len()..value.len() - 1];
            Ok(format!("timestamp[{unit}]"))
        }
        _ => Err(unknown_dtype("numpy", value)),
    }
}

fn normalize_torch_dtype(value: &str) -> Result<String, WyrdError> {
    let value = value.strip_prefix("torch.").unwrap_or(value);
    match value {
        "int8" | "int16" | "int32" | "int64" | "uint8" | "float16" | "bfloat16" | "float32"
        | "float64" | "bool" => Ok(value.to_string()),
        _ => Err(unknown_dtype("torch", value)),
    }
}

fn normalize_token(value: &str) -> Cow<'_, str> {
    Cow::Owned(value.trim().replace(' ', ""))
}

fn unknown_dtype(source: &str, value: &str) -> WyrdError {
    WyrdError::DataUnknownDataType {
        message: format!("unsupported {source} dtype: {value}"),
        details: serde_json::Value::Null,
    }
}

fn parse_call_one_arg(value: &str, name: &str) -> Option<String> {
    parse_wrapped(value, name, '(', ')').map(|inner| trim_quotes(inner).to_string())
}

fn parse_wrapped<'a>(value: &'a str, name: &str, open: char, close: char) -> Option<&'a str> {
    value
        .strip_prefix(name)?
        .strip_prefix(open)?
        .strip_suffix(close)
}

fn parse_polars_datetime(value: &str) -> Option<(String, Option<String>)> {
    let inner = parse_wrapped(value, "Datetime", '(', ')')?;
    let parts = split_top_level(inner, ',');
    let unit = parts
        .first()
        .map(|part| trim_key_value(part, "time_unit"))?;
    let unit = trim_quotes(unit).to_string();
    let timezone = parts.get(1).map(|part| trim_key_value(part, "time_zone"));
    let timezone = timezone
        .map(trim_quotes)
        .filter(|value| !value.eq_ignore_ascii_case("none") && !value.is_empty())
        .map(str::to_string);
    Some((unit, timezone))
}

fn normalize_arrow_timestamp(value: &str) -> Result<String, WyrdError> {
    let inner =
        parse_square_inner(value, "timestamp").ok_or_else(|| unknown_dtype("pyarrow", value))?;
    Ok(format!("timestamp[{}]", normalize_timestamp_inner(inner)))
}

fn normalize_arrow_timestamp_call(value: &str) -> Result<String, WyrdError> {
    let inner = parse_wrapped(value, "Timestamp", '(', ')')
        .or_else(|| parse_wrapped(value, "TimestampType", '(', ')'))
        .or_else(|| parse_wrapped(value, "timestamptype", '(', ')'))
        .ok_or_else(|| unknown_dtype("pyarrow", value))?;
    Ok(format!("timestamp[{}]", normalize_timestamp_inner(inner)))
}

fn normalize_timestamp_inner(inner: &str) -> String {
    let mut unit = "";
    let mut timezone = None;
    for part in split_top_level(inner, ',') {
        if part.contains("tz=") {
            timezone = Some(trim_quotes(trim_key_value(part, "tz")).to_string());
        } else if part.contains("unit=") {
            unit = trim_quotes(trim_key_value(part, "unit"));
        } else if unit.is_empty() {
            unit = trim_quotes(part);
        }
    }
    match timezone.filter(|value| !value.eq_ignore_ascii_case("none") && !value.is_empty()) {
        Some(timezone) => format!("{unit}, tz={timezone}"),
        None => unit.to_string(),
    }
}

fn normalize_arrow_dictionary(value: &str) -> Result<String, WyrdError> {
    let inner =
        parse_bracket_inner(value, "dictionary").ok_or_else(|| unknown_dtype("pyarrow", value))?;
    let parts = split_top_level(inner, ',');
    let mut index = None;
    let mut values = None;
    for part in &parts {
        if part.contains("indices=") {
            index = Some(trim_key_value(part, "indices"));
        } else if part.contains("values=") {
            values = Some(trim_key_value(part, "values"));
        }
    }
    let index = index.unwrap_or_else(|| parts.first().copied().unwrap_or(""));
    let values = values.unwrap_or_else(|| parts.get(1).copied().unwrap_or(""));
    Ok(format!(
        "dictionary<{}, {}>",
        normalize_pyarrow_dtype(index)?,
        normalize_pyarrow_dtype(values)?
    ))
}

fn normalize_arrow_dictionary_call(value: &str) -> Result<String, WyrdError> {
    let inner = parse_wrapped(value, "DictionaryType", '(', ')')
        .or_else(|| parse_wrapped(value, "dictionarytype", '(', ')'))
        .ok_or_else(|| unknown_dtype("pyarrow", value))?;
    let parts = split_top_level(inner, ',');
    if parts.len() < 2 {
        return Err(unknown_dtype("pyarrow", value));
    }
    Ok(format!(
        "dictionary<{}, {}>",
        normalize_pyarrow_dtype(parts[0])?,
        normalize_pyarrow_dtype(parts[1])?
    ))
}

fn normalize_arrow_list(value: &str) -> Result<String, WyrdError> {
    let inner = parse_bracket_inner(value, "list")
        .or_else(|| parse_bracket_inner(value, "large_list"))
        .ok_or_else(|| unknown_dtype("pyarrow", value))?;
    // The first colon ends the element field's name; a nested type holds others.
    let dtype = inner.split_once(':').map_or(inner, |(_, dtype)| dtype);
    Ok(format!("list<{}>", normalize_pyarrow_dtype(dtype)?))
}

fn normalize_arrow_list_call(value: &str) -> Result<String, WyrdError> {
    let inner = parse_wrapped(value, "ListType", '(', ')')
        .or_else(|| parse_wrapped(value, "LargeListType", '(', ')'))
        .or_else(|| parse_wrapped(value, "listtype", '(', ')'))
        .or_else(|| parse_wrapped(value, "largelisttype", '(', ')'))
        .ok_or_else(|| unknown_dtype("pyarrow", value))?;
    Ok(format!("list<{}>", normalize_pyarrow_dtype(inner)?))
}

fn normalize_arrow_struct(value: &str) -> Result<String, WyrdError> {
    let inner =
        parse_bracket_inner(value, "struct").ok_or_else(|| unknown_dtype("pyarrow", value))?;
    normalize_struct_fields(inner, "pyarrow")
}

fn normalize_arrow_struct_call(value: &str) -> Result<String, WyrdError> {
    let inner = parse_wrapped(value, "StructType", '(', ')')
        .or_else(|| parse_wrapped(value, "structtype", '(', ')'))
        .ok_or_else(|| unknown_dtype("pyarrow", value))?;
    normalize_struct_fields(inner, "pyarrow")
}

fn normalize_struct_fields(fields: &str, source: &str) -> Result<String, WyrdError> {
    let fields = fields
        .trim()
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
        .unwrap_or(fields);
    let values = split_top_level(fields, ',')
        .into_iter()
        .filter(|field| !field.is_empty())
        .map(|field| {
            let (name, dtype) = field
                .split_once(':')
                .ok_or_else(|| unknown_dtype(source, fields))?;
            Ok(format!(
                "{}:{}",
                trim_quotes(name),
                normalize_dtype(source, dtype)?
            ))
        })
        .collect::<Result<Vec<String>, WyrdError>>()?;
    Ok(format!("struct<{}>", values.join(", ")))
}

fn parse_bracket_inner<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .strip_prefix(prefix)?
        .strip_prefix('<')?
        .strip_suffix('>')
}

fn parse_square_inner<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .strip_prefix(prefix)?
        .strip_prefix('[')?
        .strip_suffix(']')
}

fn split_top_level(value: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0_i32;
    let mut start = 0;
    for (index, ch) in value.char_indices() {
        match ch {
            '<' | '[' | '(' | '{' => depth += 1,
            '>' | ']' | ')' | '}' => depth -= 1,
            _ if ch == delimiter && depth == 0 => {
                parts.push(value[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(value[start..].trim());
    parts
}

fn trim_key_value<'a>(value: &'a str, key: &str) -> &'a str {
    value
        .strip_prefix(key)
        .and_then(|value| value.strip_prefix('='))
        .unwrap_or(value)
}

fn trim_quotes(value: &str) -> &str {
    value.trim().trim_matches('\'').trim_matches('"')
}
#[cfg(test)]
mod tests {
    use super::normalize_dtype;
    use wyrd_spec::card::field::is_canonical_dtype;

    #[test]
    fn normalize_pandas_dtypes_from_locked_table() {
        for dtype in [
            "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "float16",
            "float32", "float64", "bool",
        ] {
            assert_eq!(normalize_dtype("pandas", dtype).unwrap(), dtype);
        }
        assert_eq!(normalize_dtype("pandas", "object").unwrap(), "utf8");
        assert_eq!(normalize_dtype("pandas", "string[python]").unwrap(), "utf8");
        assert_eq!(
            normalize_dtype("pandas", "string[pyarrow]").unwrap(),
            "utf8"
        );
        assert_eq!(
            normalize_dtype("pandas", "category").unwrap(),
            "dictionary<int32, utf8>"
        );
        assert_eq!(
            normalize_dtype("pandas", "datetime64[ns]").unwrap(),
            "timestamp[ns]"
        );
        assert_eq!(
            normalize_dtype("pandas", "datetime64[ns, UTC]").unwrap(),
            "timestamp[ns, tz=UTC]"
        );
        assert_eq!(
            normalize_dtype("pandas", "timedelta64[ns]").unwrap(),
            "duration[ns]"
        );
    }

    #[test]
    fn normalize_polars_dtypes_from_locked_table() {
        for (source, canonical) in [
            ("Int8", "int8"),
            ("Int16", "int16"),
            ("Int32", "int32"),
            ("Int64", "int64"),
            ("UInt8", "uint8"),
            ("UInt16", "uint16"),
            ("UInt32", "uint32"),
            ("UInt64", "uint64"),
            ("Float32", "float32"),
            ("Float64", "float64"),
            ("Boolean", "bool"),
            ("Utf8", "utf8"),
            ("String", "utf8"),
            ("Categorical", "dictionary<int32, utf8>"),
            ("Date", "date32"),
            ("Datetime(ns,UTC)", "timestamp[ns, tz=UTC]"),
            ("Datetime(us,None)", "timestamp[us]"),
            ("Duration(ms)", "duration[ms]"),
            ("List(Int64)", "list<int64>"),
            ("Struct(a:Int64,b:Utf8)", "struct<a:int64, b:utf8>"),
        ] {
            assert_eq!(normalize_dtype("polars", source).unwrap(), canonical);
        }
    }

    #[test]
    fn normalize_pyarrow_dtypes_from_locked_table() {
        for (source, canonical) in [
            ("Int8Type", "int8"),
            ("Int16Type", "int16"),
            ("Int32Type", "int32"),
            ("Int64Type", "int64"),
            ("UInt8Type", "uint8"),
            ("UInt16Type", "uint16"),
            ("UInt32Type", "uint32"),
            ("UInt64Type", "uint64"),
            ("Float16Type", "float16"),
            ("Float32Type", "float32"),
            ("Float64Type", "float64"),
            ("BoolType", "bool"),
            ("Utf8Type", "utf8"),
            ("LargeStringType", "utf8"),
            ("Utf8ViewType", "utf8"),
            ("BinaryType", "binary"),
            ("LargeBinaryType", "binary"),
            ("Date32Type", "date32"),
            ("Date64Type", "date64"),
            ("timestamp[ns, tz=UTC]", "timestamp[ns, tz=UTC]"),
            ("DictionaryType(int32, string)", "dictionary<int32, utf8>"),
            ("ListType(int64)", "list<int64>"),
            ("LargeListType(string)", "list<utf8>"),
            ("list<item: struct<x: int32>>", "list<struct<x:int32>>"),
            ("StructType(a:int64,b:string)", "struct<a:int64, b:utf8>"),
        ] {
            assert_eq!(normalize_dtype("pyarrow", source).unwrap(), canonical);
        }
    }

    #[test]
    fn normalize_numpy_dtypes_from_locked_table() {
        for dtype in [
            "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "float16",
            "float32", "float64",
        ] {
            assert_eq!(normalize_dtype("numpy", dtype).unwrap(), dtype);
        }
        assert_eq!(normalize_dtype("numpy", "bool_").unwrap(), "bool");
        assert_eq!(normalize_dtype("numpy", "bytes_").unwrap(), "binary");
        assert_eq!(normalize_dtype("numpy", "str_").unwrap(), "utf8");
        assert_eq!(normalize_dtype("numpy", "|S4").unwrap(), "binary");
        assert_eq!(normalize_dtype("numpy", "<U4").unwrap(), "utf8");
        assert!(normalize_dtype("numpy", "<u4").is_err());
        assert_eq!(
            normalize_dtype("numpy", "datetime64[ns]").unwrap(),
            "timestamp[ns]"
        );
    }

    #[test]
    fn normalize_torch_dtypes_from_locked_table() {
        for dtype in [
            "int8", "int16", "int32", "int64", "uint8", "float16", "bfloat16", "float32",
            "float64", "bool",
        ] {
            assert_eq!(normalize_dtype("torch", dtype).unwrap(), dtype);
            assert_eq!(
                normalize_dtype("torch", &format!("torch.{dtype}")).unwrap(),
                dtype
            );
        }
    }

    #[test]
    fn normalize_unknown_dtype_returns_wyrd_error_code() {
        let error = normalize_dtype("numpy", "complex64").unwrap_err();
        assert_eq!(error.code(), "WYRD_DATA_400_UNKNOWN_DATA_TYPE");
    }

    #[test]
    fn normalized_dtypes_are_accepted_by_spec_predicate() {
        for (source, dtype) in [
            ("pandas", "category"),
            ("polars", "List(Int64)"),
            ("pyarrow", "StructType(a:int64,b:string)"),
            ("numpy", "datetime64[ns]"),
            ("torch", "torch.float32"),
        ] {
            let canonical = normalize_dtype(source, dtype).unwrap();
            assert!(
                is_canonical_dtype(&canonical),
                "{source} dtype {dtype} normalized to non-canonical {canonical}"
            );
        }
    }
}

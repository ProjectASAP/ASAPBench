use super::*;

// ---------- what every row does with what it named ----------

/// Materialise at the item type this row ingests: the value column, read at
/// the row's own width. The stream is moved into an `Rc` rather than copied:
/// every measurement of this row reads the same one.
pub(super) fn peel<T: ColumnItem>(
    value_column: &ValueColumn,
    table: GeneratedTable,
) -> Result<Rc<Vec<T>>, RunError> {
    let column = table.into_column(value_column.index)?;
    Ok(Rc::new(T::from_column(column)?))
}

/// The same, for the grouped rows: the columns before the value column joined
/// with `;` into one key, paired with the value. The join happens here rather
/// than on the insert path, so a wrapper feeding a library that takes `"a;b"`
/// pays nothing for it per item.
pub(super) fn peel_labeled<V: ColumnItem>(
    value_column: &ValueColumn,
    table: GeneratedTable,
) -> Result<Rc<Vec<(String, V)>>, RunError> {
    let (labels, values) = label_columns::<V>(value_column, table)?;
    let mut items = Vec::with_capacity(values.len());
    for (row, value) in values.into_iter().enumerate() {
        let mut key = String::new();
        for (column, labels) in labels.iter().enumerate() {
            if labels[row].contains(';') {
                return Err(RunError::Sketch(format!(
                    "label {:?} in label column {column} contains ';', which this row uses to \
                     join a record's labels into one key",
                    labels[row],
                )));
            }
            if column > 0 {
                key.push(';');
            }
            key.push_str(&labels[row]);
        }
        items.push((key, value));
    }
    Ok(Rc::new(items))
}

#[allow(clippy::type_complexity)]
/// The same records with the label values kept apart, as ASAPQuery's
/// `KeyByLabelValues` holds them.
pub(super) fn peel_grouped<V: ColumnItem>(
    value_column: &ValueColumn,
    table: GeneratedTable,
) -> Result<Rc<Vec<(Vec<String>, V)>>, RunError> {
    let (labels, values) = label_columns::<V>(value_column, table)?;
    let items = values
        .into_iter()
        .enumerate()
        .map(|(row, value)| (labels.iter().map(|c| c[row].clone()).collect(), value))
        .collect();
    Ok(Rc::new(items))
}

/// The label columns, and the value column at the row's width.
#[allow(clippy::type_complexity)]
fn label_columns<V: ColumnItem>(
    value_column: &ValueColumn,
    table: GeneratedTable,
) -> Result<(Vec<Vec<String>>, Vec<V>), RunError> {
    let value_column = value_column.index;
    if value_column == 0 {
        return Err(RunError::Sketch(format!(
            "this row ingests labelled records, so it needs at least one label \
             column before the value column; the table has {} column(s)",
            table.column_num,
        )));
    }
    let titles = table.column_title.clone();
    let mut columns = table.into_columns();
    if value_column >= columns.len() {
        return Err(RunError::Sketch(format!(
            "column {value_column} was asked for, but the table holds {}",
            columns.len(),
        )));
    }
    let values = V::from_column(columns.remove(value_column)).map_err(|e| {
        RunError::Sketch(format!(
            "value column '{}': {e}. The value column's data_type has to be the \
             row's item type",
            titles[value_column],
        ))
    })?;
    columns.truncate(value_column);
    let labels: Vec<Vec<String>> = columns
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            String::from_column(c).map_err(|e| {
                RunError::Sketch(format!(
                    "label column '{}': {e}. Label columns are rendered as text, \
                     so their data_type has to be `string`",
                    titles[i],
                ))
            })
        })
        .collect::<Result<_, RunError>>()?;
    Ok((labels, values))
}

pub(super) fn peel_keyed<K: ColumnItem>(
    value_column: &ValueColumn,
    table: GeneratedTable,
) -> Result<Rc<Vec<(K, i64)>>, RunError> {
    let value_column = value_column.index;
    if value_column == 0 {
        return Err(RunError::Sketch(format!(
            "this row ingests keyed records, so it needs a key column before the \
             value column; the table has {} column(s)",
            table.column_num,
        )));
    }
    let titles = table.column_title.clone();
    let mut columns = table.into_columns();
    if value_column >= columns.len() {
        return Err(RunError::Sketch(format!(
            "column {value_column} was asked for, but the table holds {}",
            columns.len(),
        )));
    }
    let values = i64::from_column(columns.remove(value_column)).map_err(|e| {
        RunError::Sketch(format!(
            "value column '{}': {e}. A keyed row weights its keys with `i64`",
            titles[value_column],
        ))
    })?;
    let keys = K::from_column(columns.remove(KEYED_KEY_COLUMN)).map_err(|e| {
        RunError::Sketch(format!(
            "key column '{}': {e}. A keyed row hashes its keys at the width \
             `--dtype` names",
            titles[KEYED_KEY_COLUMN],
        ))
    })?;
    Ok(Rc::new(keys.into_iter().zip(values).collect()))
}

/// The ordered rows build at every numeric width and at neither `string`: a
/// quantile cell stores what it can compare, and text is the one thing the
/// generator renders that carries no order to compare on. The cardinality rows
/// read every width, so they never reach this. The rows that read no width at
/// all are handed the data the frontend generated, and materialising it at the
/// row's own item type is what catches a stream they cannot ingest.
pub(super) fn no_build_at(req: &Requirement, got: Dtype) -> RunError {
    RunError::Sketch(format!(
        "{}/{} builds at i64, u64 or f64; --dtype {} is none of them",
        req.variant,
        req.library,
        got.name(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aqpbm_core::ColumnData;

    #[test]
    fn a_label_holding_the_join_separator_is_refused() {
        let table = GeneratedTable::new(
            vec!["host".into(), "value".into()],
            vec![
                ColumnData::String(vec!["a".into(), "b;c".into()]),
                ColumnData::Float64(vec![1.0, 2.0]),
            ],
        )
        .expect("table");
        let value_column = ValueColumn {
            index: 1,
            key_offset: None,
        };
        let err = peel_labeled::<f64>(&value_column, table)
            .expect_err("refused")
            .to_string();
        assert!(err.contains("\"b;c\""), "{err}");
    }
}

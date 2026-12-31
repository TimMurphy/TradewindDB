//! Table definitions.
//!
//! The catalog is a B+tree of rows. A table is a row with its name and root
//! page, followed by a row for each column with its name, type and whether it
//! is `NOT NULL`. Being spread over rows, a definition can be any size.

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::sql::ast::Column;
use crate::storage::btree::{self, Cursor};
use crate::storage::pager::{PageNo, Pager};
use crate::storage::row;
use crate::value::{DataType, Value};

pub struct Table {
    pub name: String,
    pub root: PageNo,
    pub columns: Vec<Column>,
}

impl Table {
    pub fn column_index(&self, name: &str) -> Result<usize> {
        self.columns
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| Error::Semantic(format!("table '{}' has no column '{name}'", self.name)))
    }

    /// The index and type of a column, as binding an expression needs them.
    pub fn resolve(&self, name: &str) -> Result<(usize, DataType)> {
        let index = self.column_index(name)?;
        Ok((index, self.columns[index].data_type))
    }
}

pub struct Catalog {
    tables: HashMap<String, Table>,
    /// The names of the tables created since the last commit.
    uncommitted: Vec<String>,
}

impl Catalog {
    /// Reads the catalog, or creates it in a new database.
    pub fn load(pager: &mut Pager) -> Result<Catalog> {
        if pager.catalog_root() == 0 {
            let root = btree::create(pager)?;
            pager.set_catalog_root(root);
            pager.commit()?;
        }

        let mut tables = Vec::new();
        let root = pager.catalog_root();
        let mut cursor = Cursor::new(pager, root)?;
        while let Some((_, entry)) = cursor.next(pager)? {
            match row::decode(entry)?.as_slice() {
                [Value::Text(name), Value::Integer(root)] => tables.push(Table {
                    name: name.clone(),
                    root: PageNo::try_from(*root).map_err(|_| damaged())?,
                    columns: Vec::new(),
                }),
                [
                    Value::Text(name),
                    Value::Integer(data_type),
                    Value::Boolean(not_null),
                ] => {
                    let table = tables.last_mut().ok_or_else(damaged)?;
                    table.columns.push(Column {
                        name: name.clone(),
                        data_type: decode_type(*data_type)?,
                        not_null: *not_null,
                    });
                }
                _ => return Err(damaged()),
            }
        }
        let tables = tables.into_iter().map(|t| (t.name.clone(), t)).collect();
        Ok(Catalog {
            tables,
            uncommitted: Vec::new(),
        })
    }

    /// To be called when the pager has committed.
    pub fn commit(&mut self) {
        self.uncommitted.clear();
    }

    /// To be called when the pager has rolled back.
    pub fn rollback(&mut self) {
        for name in self.uncommitted.drain(..) {
            self.tables.remove(&name);
        }
    }

    pub fn table(&self, name: &str) -> Result<&Table> {
        self.tables
            .get(name)
            .ok_or_else(|| Error::Semantic(format!("there is no table '{name}'")))
    }

    pub fn create_table(
        &mut self,
        pager: &mut Pager,
        name: String,
        columns: Vec<Column>,
    ) -> Result<()> {
        if self.tables.contains_key(&name) {
            return Err(Error::Semantic(format!("table '{name}' already exists")));
        }
        for (i, column) in columns.iter().enumerate() {
            if columns[..i].iter().any(|c| c.name == column.name) {
                return Err(Error::Semantic(format!(
                    "column '{}' is defined twice",
                    column.name
                )));
            }
        }

        let root = btree::create(pager)?;
        let mut entries = vec![vec![
            Value::Text(name.clone()),
            Value::Integer(i64::from(root)),
        ]];
        entries.extend(columns.iter().map(|c| {
            vec![
                Value::Text(c.name.clone()),
                Value::Integer(encode_type(c.data_type)),
                Value::Boolean(c.not_null),
            ]
        }));
        append(pager, pager.catalog_root(), entries.into_iter().map(Ok))?;
        pager.schema_changed();

        // Last, so that the catalog is unchanged if anything above fails.
        let table = Table {
            name: name.clone(),
            root,
            columns,
        };
        self.uncommitted.push(name.clone());
        self.tables.insert(name, table);
        Ok(())
    }
}

/// Adds rows to the end of a tree, giving each the next unused key. Returns
/// how many there were.
pub fn append(
    pager: &mut Pager,
    root: PageNo,
    rows: impl Iterator<Item = Result<Vec<Value>>>,
) -> Result<u64> {
    let mut last = btree::last_key(pager, root)?.unwrap_or(0);
    let mut added = 0;
    for row in rows {
        last = last
            .checked_add(1)
            .ok_or_else(|| Error::Limit("the table has run out of row ids".into()))?;
        btree::insert(pager, root, last, &row::encode(&row?)?)?;
        added += 1;
    }
    Ok(added)
}

fn encode_type(data_type: DataType) -> i64 {
    match data_type {
        DataType::Integer => 1,
        DataType::Text => 2,
        DataType::Boolean => 3,
    }
}

fn decode_type(code: i64) -> Result<DataType> {
    match code {
        1 => Ok(DataType::Integer),
        2 => Ok(DataType::Text),
        3 => Ok(DataType::Boolean),
        _ => Err(damaged()),
    }
}

fn damaged() -> Error {
    Error::corrupt("the catalog is damaged")
}

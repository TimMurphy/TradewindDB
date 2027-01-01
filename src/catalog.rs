//! Table definitions.
//!
//! The catalog is a B+tree of rows. A table is a row with its name and root
//! page, followed by a row for each column with its name, type and whether it
//! is `NOT NULL`. Being spread over rows, a definition can be any size.

use std::collections::HashMap;

use crate::changes::{self, TableId};
use crate::error::{Error, Result};
use crate::sql::ast::Column;
use crate::storage::btree::{self, Cursor};
use crate::storage::pager::{PageNo, Pager};
use crate::storage::row;
use crate::value::{DataType, Value};

pub struct Table {
    pub name: String,
    pub id: TableId,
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
    /// The version of the definitions that this has.
    version: u32,
    /// The names of the tables created since the last commit, in order.
    uncommitted: Vec<String>,
}

impl Catalog {
    /// Reads the catalog, or creates it in a new database.
    pub fn load(pager: &mut Pager) -> Result<Catalog> {
        if pager.catalog_root() == 0 {
            let root = btree::create::<u64>(pager)?;
            pager.set_catalog_root(root);
            pager.commit()?;
        }

        let mut tables = Vec::new();
        let root = pager.catalog_root();
        let mut cursor = Cursor::<u64>::new(pager, root)?;
        while let Some((_, entry)) = cursor.next(pager)? {
            match row::decode(entry)?.as_slice() {
                [Value::Text(name), Value::Integer(root)] => tables.push(Table {
                    name: name.clone(),
                    id: TableId::Stored(PageNo::try_from(*root).map_err(|_| damaged())?),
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
            version: pager.schema_version(),
            uncommitted: Vec::new(),
        })
    }

    /// Whether the definitions in the file are the ones that this has, leaving
    /// aside tables created since the last commit.
    pub fn is_current(&self, pager: &Pager) -> bool {
        self.version == pager.schema_version()
    }

    /// Writes the definitions of the tables created since the last commit,
    /// and gives each a root page. Returns these, in the order in which the
    /// tables were created.
    pub fn apply(&self, pager: &mut Pager) -> Result<Vec<PageNo>> {
        let mut roots = Vec::with_capacity(self.uncommitted.len());
        for name in &self.uncommitted {
            let root = btree::create::<u64>(pager)?;
            let entries = encode_table(name, root, &self.tables[name].columns)?;
            changes::append(pager, pager.catalog_root(), &entries)?;
            pager.schema_changed();
            roots.push(root);
        }
        Ok(roots)
    }

    /// Whether any tables have been created since the last commit.
    pub fn has_changes(&self) -> bool {
        !self.uncommitted.is_empty()
    }

    /// To be called when the pager has committed, with what
    /// [`Catalog::apply`] returned, and the version of the definitions if this
    /// has all of them.
    pub fn commit(&mut self, roots: &[PageNo], version: Option<u32>) {
        self.version = version.unwrap_or(self.version);
        for (name, &root) in self.uncommitted.drain(..).zip(roots) {
            if let Some(table) = self.tables.get_mut(&name) {
                table.id = TableId::Stored(root);
            }
        }
    }

    /// Forgets the tables created since the last commit.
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

    /// Adds a table. It is written to the file by [`Catalog::apply`]. Waits if
    /// another transaction has created one with the same name, and fails if it
    /// was committed since the snapshot.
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

        // The root page isn't known yet, but any takes up the same space.
        for entry in encode_table(&name, 0, &columns)? {
            btree::check_size(&entry)?;
        }

        // The catalog's rows are never claimed for anything else. Two names
        // with the same hash only make one transaction wait for no reason.
        pager.claim(pager.catalog_root(), &[hash(&name)])?;
        if pager.look_for_changes()? {
            pager.show_written();
            let newest = match self.is_current(pager) {
                true => Ok(None),
                false => Catalog::load(pager).map(Some),
            };
            pager.show_snapshot();
            if newest?.is_some_and(|newest| newest.tables.contains_key(&name)) {
                pager.settle()?;
                return Err(Error::Conflict(
                    "another transaction has created a table with the same name".into(),
                ));
            }
        }

        let table = Table {
            name: name.clone(),
            id: TableId::New(self.uncommitted.len()),
            columns,
        };
        self.uncommitted.push(name.clone());
        self.tables.insert(name, table);
        Ok(())
    }
}

/// FNV-1a, which every program has to agree on.
fn hash(name: &str) -> u64 {
    name.bytes().fold(0xCBF2_9CE4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3)
    })
}

/// The rows of the catalog that define a table.
fn encode_table(name: &str, root: PageNo, columns: &[Column]) -> Result<Vec<Vec<u8>>> {
    let table = [
        Value::Text(name.to_string()),
        Value::Integer(i64::from(root)),
    ];
    let mut entries = vec![row::encode(&table)?];
    for column in columns {
        entries.push(row::encode(&[
            Value::Text(column.name.clone()),
            Value::Integer(encode_type(column.data_type)),
            Value::Boolean(column.not_null),
        ])?);
    }
    Ok(entries)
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

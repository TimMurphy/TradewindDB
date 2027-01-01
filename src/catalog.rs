//! Table definitions.
//!
//! The catalog is a B+tree of rows. A table is a row with its name and root
//! page, followed by a row for each column with its name, type and whether it
//! is `NOT NULL`. Being spread over rows, a definition can be any size.
//!
//! An index is a row somewhere after its table, with its name or `NULL`, the
//! root pages of the table and of the index, whether it is unique, and how far
//! it has been built. A row for each of its columns follows, with the column's
//! position in the table.

use std::collections::{HashMap, HashSet};

use crate::changes::{self, TableId};
use crate::error::{Error, Result};
use crate::sql::ast::{Column, UniqueKey};
use crate::storage::btree::{self, Cursor};
use crate::storage::entry;
use crate::storage::pager::{PageNo, Pager};
use crate::storage::row;
use crate::value::{DataType, Value};

pub struct Table {
    pub name: String,
    pub id: TableId,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Index {
    /// `None` if it belongs to a primary key or a `UNIQUE` of its table.
    pub name: Option<String>,
    pub root: PageNo,
    /// The positions of its columns in the table.
    pub columns: Vec<usize>,
    pub unique: bool,
    /// While it is being built, the id of the last row that was looked at.
    /// Those after it aren't in the index yet. `None` if it is finished.
    pub built_to: Option<u64>,
}

impl Index {
    /// The values of the index's columns in a row.
    fn values(&self, row: &[Value]) -> Result<Vec<Value>> {
        let values = self.columns.iter().map(|&column| row.get(column).cloned());
        let values: Option<_> = values.collect();
        values.ok_or_else(|| Error::corrupt("a row has too few columns"))
    }

    /// The key and value of a row's entry. Fails if they are too large, which
    /// doesn't depend on the row's id.
    pub fn entry(&self, row: &[Value], id: u64) -> Result<(Vec<u8>, Vec<u8>)> {
        entry::entry(&self.values(row)?, self.unique, id)
    }

    /// The key that no other row can have as well, if there is one: only a
    /// unique index has any, and not for rows with a `NULL`. Fails if the row's
    /// entry is too large in any case.
    pub fn unique_key(&self, row: &[Value]) -> Result<Option<Vec<u8>>> {
        let (key, id) = self.entry(row, 0)?;
        Ok((!id.is_empty()).then_some(key))
    }
}

impl Table {
    /// Fails if changing the rows would leave an index out of date.
    pub fn check_writable(&self) -> Result<()> {
        if self.indexes.iter().any(|index| index.built_to.is_some()) {
            return Err(Error::Semantic(format!(
                "table '{}' has an unfinished index, which this version can't keep up to date",
                self.name
            )));
        }
        Ok(())
    }

    /// An index for a key of this table. It has no root page yet.
    fn new_index(&self, key: &UniqueKey) -> Result<Index> {
        let mut columns = Vec::with_capacity(key.columns.len());
        for name in &key.columns {
            let column = self.column_index(name)?;
            if columns.contains(&column) {
                return Err(Error::Semantic(format!(
                    "column '{name}' is listed twice in a key"
                )));
            }
            columns.push(column);
        }
        Ok(Index {
            name: None,
            root: 0,
            columns,
            unique: true,
            built_to: None,
        })
    }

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

        let mut tables: Vec<Table> = Vec::new();
        // Each with the root page of its table.
        let mut indexes: Vec<(TableId, Index)> = Vec::new();
        let root = pager.catalog_root();
        let mut cursor = Cursor::<u64>::new(pager, root)?;
        while let Some((_, entry)) = cursor.next(pager)? {
            match row::decode(entry)?.as_slice() {
                [Value::Text(name), Value::Integer(root)] => tables.push(Table {
                    name: name.clone(),
                    id: TableId::Stored(decode_root(*root)?),
                    columns: Vec::new(),
                    indexes: Vec::new(),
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
                [
                    name @ (Value::Text(_) | Value::Null),
                    Value::Integer(table),
                    Value::Integer(root),
                    Value::Boolean(unique),
                    built_to @ (Value::Integer(_) | Value::Null),
                ] => {
                    let index = Index {
                        name: match name {
                            Value::Text(name) => Some(name.clone()),
                            _ => None,
                        },
                        root: decode_root(*root)?,
                        columns: Vec::new(),
                        unique: *unique,
                        built_to: match built_to {
                            Value::Integer(row) => Some(row.cast_unsigned()),
                            _ => None,
                        },
                    };
                    indexes.push((TableId::Stored(decode_root(*table)?), index));
                }
                [Value::Integer(column)] => {
                    let (_, index) = indexes.last_mut().ok_or_else(damaged)?;
                    let column = usize::try_from(*column).map_err(|_| damaged())?;
                    index.columns.push(column);
                }
                _ => return Err(damaged()),
            }
        }
        let mut names = HashSet::new();
        for (id, index) in indexes {
            let mut tables = tables.iter_mut();
            let table = tables.find(|table| table.id == id).ok_or_else(damaged)?;
            let has_columns =
                !index.columns.is_empty() && index.columns.iter().all(|&i| i < table.columns.len());
            let is_new = index.name.iter().all(|name| names.insert(name.clone()));
            if !has_columns || !is_new {
                return Err(damaged());
            }
            table.indexes.push(index);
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
    /// and gives them and their indexes root pages. If this or the commit
    /// fails, [`Catalog::rollback`] has to follow.
    pub fn apply(&mut self, pager: &mut Pager) -> Result<()> {
        for name in &self.uncommitted {
            let table = self.tables.get_mut(name).ok_or_else(damaged)?;
            let root = btree::create::<u64>(pager)?;
            table.id = TableId::Stored(root);
            let mut entries = encode_table(name, root, &table.columns)?;
            for index in &mut table.indexes {
                index.root = btree::create::<Vec<u8>>(pager)?;
                entries.extend(encode_index(root, index)?);
            }
            changes::append(pager, pager.catalog_root(), &entries)?;
            pager.schema_changed();
        }
        Ok(())
    }

    /// Whether any tables have been created since the last commit.
    pub fn has_changes(&self) -> bool {
        !self.uncommitted.is_empty()
    }

    /// To be called when the pager has committed what [`Catalog::apply`] wrote,
    /// with the version of the definitions if this has all of them.
    pub fn commit(&mut self, version: Option<u32>) {
        self.version = version.unwrap_or(self.version);
        self.uncommitted.clear();
    }

    /// Forgets the tables created since the last commit.
    pub fn rollback(&mut self) {
        for name in self.uncommitted.drain(..) {
            self.tables.remove(&name);
        }
    }

    #[cfg(test)]
    pub fn tables(&self) -> impl Iterator<Item = &Table> {
        self.tables.values()
    }

    pub fn table(&self, name: &str) -> Result<&Table> {
        self.tables
            .get(name)
            .ok_or_else(|| Error::Semantic(format!("there is no table '{name}'")))
    }

    /// Finds a table by what its changes are kept under, even if it got its
    /// root page since.
    pub fn table_with_id(&self, id: TableId) -> Result<&Table> {
        let table = match id {
            TableId::New(number) => {
                let name = self.uncommitted.get(number);
                name.and_then(|name| self.tables.get(name))
            }
            TableId::Stored(_) => self.tables.values().find(|table| table.id == id),
        };
        table.ok_or_else(damaged)
    }

    /// Adds a table. It is written to the file by [`Catalog::apply`]. Waits if
    /// another transaction has created one with the same name, and fails if it
    /// was committed since the snapshot.
    pub fn create_table(
        &mut self,
        pager: &mut Pager,
        name: String,
        columns: Vec<Column>,
        keys: Vec<UniqueKey>,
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

        let mut table = Table {
            name: name.clone(),
            id: TableId::New(self.uncommitted.len()),
            columns,
            indexes: Vec::new(),
        };
        if keys.iter().filter(|key| key.primary).count() > 1 {
            return Err(Error::Semantic(format!(
                "table '{name}' has more than one primary key"
            )));
        }
        for key in keys {
            let index = table.new_index(&key)?;
            if key.primary {
                for &column in &index.columns {
                    table.columns[column].not_null = true;
                }
            }
            table.indexes.push(index);
        }

        // The root page isn't known yet, but any takes up the same space.
        for entry in encode_table(&name, 0, &table.columns)? {
            btree::check_size(&entry)?;
        }

        // The catalog's rows are never claimed for anything else. Two names
        // with the same hash only make one transaction wait for no reason.
        pager.claim(pager.catalog_root(), &[changes::hash(name.as_bytes())])?;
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

        self.uncommitted.push(name.clone());
        self.tables.insert(name, table);
        Ok(())
    }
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

/// The rows of the catalog that define an index. `table` is the root page of
/// its table.
fn encode_index(table: PageNo, index: &Index) -> Result<Vec<Vec<u8>>> {
    let mut entries = vec![row::encode(&[
        index.name.clone().map_or(Value::Null, Value::Text),
        Value::Integer(i64::from(table)),
        Value::Integer(i64::from(index.root)),
        Value::Boolean(index.unique),
        index
            .built_to
            .map_or(Value::Null, |row| Value::Integer(row.cast_signed())),
    ])?];
    for &column in &index.columns {
        entries.push(row::encode(&[Value::Integer(column as i64)])?);
    }
    Ok(entries)
}

fn decode_root(root: i64) -> Result<PageNo> {
    PageNo::try_from(root).map_err(|_| damaged())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use crate::testing::sim_disk::SimDisk;

    /// A database with the tables `a` and `b`, which have two columns each, and
    /// their root pages.
    fn disk_with_tables() -> (SimDisk, [PageNo; 2]) {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        for name in ["a", "b"] {
            db.execute(&format!("CREATE TABLE {name} (x INTEGER, y TEXT)"))
                .unwrap();
        }
        db.execute("INSERT INTO a VALUES (1, 'one')").unwrap();
        db.close().unwrap();
        let mut pager = open(&disk);
        let catalog = Catalog::load(&mut pager).unwrap();
        let root = |name| match catalog.tables[name].id {
            TableId::Stored(root) => root,
            TableId::New(_) => unreachable!(),
        };
        let roots = [root("a"), root("b")];
        (disk, roots)
    }

    fn open(disk: &SimDisk) -> Pager {
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        pager.begin().unwrap();
        pager
    }

    /// Adds these rows to the catalog.
    fn append(disk: &SimDisk, entries: &[Vec<u8>]) {
        let mut pager = open(disk);
        pager.start_writing().unwrap();
        let root = pager.catalog_root();
        changes::append(&mut pager, root, entries).unwrap();
        pager.schema_changed();
        pager.commit().unwrap();
        pager.close().unwrap();
    }

    fn index(name: Option<&str>, root: PageNo, columns: &[usize]) -> Index {
        Index {
            name: name.map(String::from),
            root,
            columns: columns.to_vec(),
            unique: false,
            built_to: None,
        }
    }

    #[test]
    fn indexes_are_found_again() {
        let (disk, [a, b]) = disk_with_tables();
        let of_a = || {
            let primary = Index {
                unique: true,
                ..index(None, 20, &[1, 0])
            };
            let unfinished = Index {
                built_to: Some(u64::MAX),
                ..index(Some("i"), 21, &[0])
            };
            [primary, unfinished, index(None, 22, &[1])]
        };
        let of_b = || [index(Some("j"), 23, &[1])];
        // Those of one table don't have to be next to each other.
        let [first, second, third] = of_a();
        let [other] = of_b();
        for (table, index) in [(a, first), (b, other), (a, second), (a, third)] {
            append(&disk, &encode_index(table, &index).unwrap());
        }

        let mut pager = open(&disk);
        let catalog = Catalog::load(&mut pager).unwrap();
        assert_eq!(catalog.tables["a"].indexes, of_a());
        assert_eq!(catalog.tables["b"].indexes, of_b());
        pager.close().unwrap();

        // The table can be read, but not changed without updating its indexes.
        let mut db = Database::open_on(Box::new(disk)).unwrap();
        db.execute("SELECT * FROM a").unwrap();
        for sql in [
            "INSERT INTO a VALUES (2, 'two')",
            "UPDATE a SET x = 2",
            "DELETE FROM a",
        ] {
            let error = db.execute(sql).unwrap_err().to_string();
            assert!(error.contains("unfinished index"), "{error}");
        }
        db.execute("CREATE TABLE c (x INTEGER)").unwrap();
        db.execute("INSERT INTO c VALUES (1)").unwrap();
    }

    #[test]
    fn damaged_indexes_are_noticed() {
        let (good, [a, _]) = disk_with_tables();
        let encode = |table, index| encode_index(table, &index).unwrap();
        let fine = || encode(a, index(Some("i"), 20, &[0]));
        let cases = [
            ("no such table", encode(20, index(None, 20, &[0]))),
            ("no columns", encode(a, index(None, 20, &[]))),
            ("no such column", encode(a, index(None, 20, &[0, 2]))),
            ("the same name twice", [fine(), fine()].concat()),
            ("only a column", fine().split_off(1)),
            (
                "a negative column",
                vec![
                    fine().remove(0),
                    row::encode(&[Value::Integer(-1)]).unwrap(),
                ],
            ),
        ];
        append(&good.fork(), &fine());
        for (case, entries) in cases {
            let disk = good.fork();
            append(&disk, &entries);
            let result = Database::open_on(Box::new(disk));
            assert!(matches!(result, Err(Error::Corrupt(_))), "{case}");
        }
    }
}

//! Table definitions.
//!
//! The catalog is a B+tree of rows. A table is a row with its name, and a number
//! with the root page of its large values, or 0 if it has none, in the upper half
//! and its own root page in the lower. It is followed by a row for each column
//! with its name, type and whether it is `NOT NULL`. Being spread over rows, a
//! definition can be any size.
//!
//! An index is a row somewhere after its table, with its name or `NULL`, the
//! root pages of the table and of the index, whether it is unique, how far it has
//! been built, as [`Build`] says, and whether it is the table's primary key.
//! Right after it comes a row for each of its columns, with the column's position
//! in the table.
//!
//! What was written before version 6 of the format lacks the last value of a
//! table and of an index.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::changes::{self, TableId};
use crate::error::{Error, Result};
use crate::sql::ast::{Column, UniqueKey};
use crate::storage::btree::{self, Cursor};
use crate::storage::entry;
use crate::storage::pager::{PageNo, Pager};
use crate::storage::row;
use crate::value::{DataType, Digits, Value};

#[derive(Clone)]
pub struct Table {
    pub name: String,
    pub id: TableId,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    /// The root page of the tree for its large values, or 0 as long as there
    /// haven't been any.
    pub values: PageNo,
    /// The key of its first row in the catalog.
    key: u64,
}

/// How far an index has been built. Until it is finished, only commits use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    /// `NULL` in the file.
    Finished,
    /// It has the rows up to the one with this id, and every commit keeps that
    /// part up to date. A number in the file.
    To(u64),
    /// Somebody has committed a row that the index can't have, so whoever is
    /// building it has to give up. `FALSE` in the file.
    Failed,
}

impl Build {
    fn encode(self) -> Value {
        match self {
            Build::Finished => Value::Null,
            Build::To(row) => Value::Integer(row.cast_signed()),
            Build::Failed => Value::Boolean(false),
        }
    }

    fn decode(value: &Value) -> Result<Build> {
        match value {
            Value::Null => Ok(Build::Finished),
            Value::Integer(row) => Ok(Build::To(row.cast_unsigned())),
            Value::Boolean(false) => Ok(Build::Failed),
            _ => Err(damaged()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    /// `None` if it belongs to a primary key or a `UNIQUE` of its table.
    pub name: Option<String>,
    pub root: PageNo,
    /// The positions of its columns in the table.
    pub columns: Vec<usize>,
    pub unique: bool,
    /// Whether it belongs to the primary key. Isn't known if an older version has
    /// created the table, and then this is `false`.
    pub primary: bool,
    pub build: Build,
    /// The key of its first row in the catalog.
    key: u64,
    /// Whether the current transaction has dropped it.
    dropped: bool,
}

impl Index {
    #[cfg(test)]
    pub fn sample(root: PageNo, columns: &[usize], unique: bool) -> Index {
        Index {
            name: None,
            root,
            columns: columns.to_vec(),
            unique,
            primary: false,
            build: Build::Finished,
            key: 0,
            dropped: false,
        }
    }

    /// Whether statements can rely on it, and have to keep it unique.
    pub fn is_usable(&self) -> bool {
        self.build == Build::Finished && !self.dropped
    }

    pub fn is_dropped(&self) -> bool {
        self.dropped
    }

    /// Whether commits have to keep the entry of this row up to date.
    pub fn has_row(&self, id: u64) -> bool {
        match self.build {
            Build::Finished => true,
            Build::To(last) => id <= last,
            Build::Failed => false,
        }
    }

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
    #[cfg(test)]
    pub fn sample(columns: Vec<Column>, indexes: Vec<Index>) -> Table {
        Table {
            name: "t".into(),
            id: TableId::New(0),
            columns,
            indexes,
            values: 0,
            key: 0,
        }
    }

    /// The statement that creates this table, without its indexes that have a
    /// name.
    pub fn sql(&self) -> String {
        let mut keys: Vec<&Index> = self.indexes.iter().collect();
        keys.retain(|index| index.name.is_none());
        let columns = self.columns.iter().enumerate().map(|(place, column)| {
            let own = keys.iter().position(|key| key.columns == [place]);
            let own = own.map(|number| keys.remove(number));
            let key = match own {
                Some(key) if key.primary => " PRIMARY KEY",
                Some(_) => " UNIQUE",
                None => "",
            };
            // The primary key says that already.
            let is_primary = own.is_some_and(|key| key.primary);
            let not_null = if column.not_null && !is_primary {
                " NOT NULL"
            } else {
                ""
            };
            format!("{} {}{not_null}{key}", column.name, column.data_type)
        });
        let mut lines: Vec<_> = columns.collect();
        lines.extend(keys.iter().map(|key| {
            let kind = if key.primary { "PRIMARY KEY" } else { "UNIQUE" };
            format!("{kind} ({})", self.column_names(key))
        }));
        format!("CREATE TABLE {} (\n  {}\n)", self.name, lines.join(",\n  "))
    }

    /// The statement that creates an index, if it has a name.
    pub fn index_sql(&self, index: &Index) -> Option<String> {
        let name = index.name.as_ref()?;
        let unique = if index.unique { "UNIQUE " } else { "" };
        let columns = self.column_names(index);
        Some(format!(
            "CREATE {unique}INDEX {name} ON {} ({columns})",
            self.name
        ))
    }

    fn column_names(&self, index: &Index) -> String {
        let columns = index.columns.iter();
        let names = columns.map(|&column| &self.columns[column].name[..]);
        names.collect::<Vec<_>>().join(", ")
    }

    /// The error for two rows with the same key in a unique index.
    pub fn duplicate(&self, index: &Index) -> Error {
        let columns = index.columns.iter();
        let names: Vec<_> = columns
            .map(|&column| format!("'{}'", self.columns[column].name))
            .collect();
        let (value, column) = match names.len() {
            1 => ("value", "column"),
            _ => ("values", "columns"),
        };
        Error::Constraint(format!(
            "two rows of table '{}' have the same {value} in {column} {}",
            self.name,
            names.join(", ")
        ))
    }

    /// A unique index without a name for some columns of this table. It has no
    /// root page yet.
    fn new_index(&self, names: &[String]) -> Result<Index> {
        let mut columns = Vec::with_capacity(names.len());
        for name in names {
            let column = self.column_index(name)?;
            if columns.contains(&column) {
                return Err(Error::Semantic(format!("column '{name}' is listed twice")));
            }
            columns.push(column);
        }
        Ok(Index {
            name: None,
            root: 0,
            columns,
            unique: true,
            primary: false,
            build: Build::Finished,
            key: 0,
            dropped: false,
        })
    }

    /// Whether each column of the table is in one of these lists.
    pub fn columns_in<'i>(&self, lists: impl Iterator<Item = &'i [usize]>) -> Vec<bool> {
        let mut found = vec![false; self.columns.len()];
        for &column in lists.flatten() {
            found[column] = true;
        }
        found
    }

    pub fn column_index(&self, name: &str) -> Result<usize> {
        self.columns
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| Error::Semantic(format!("table '{}' has no column '{name}'", self.name)))
    }
}

pub struct Catalog {
    /// Shared, so that a query can keep those that it reads.
    tables: HashMap<String, Arc<Table>>,
    /// The version of the definitions that this has.
    version: u32,
    /// The names of the tables created since the last commit, in order.
    uncommitted: Vec<String>,
    /// The table of an index created since then, and the index's name.
    created: Option<(String, String)>,
    /// The tables of which indexes have been dropped since then.
    dropped: HashSet<String>,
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
        while let Some((key, entry)) = cursor.next(pager)? {
            match row::decode(entry)?.as_slice() {
                [Value::Text(name), Value::Integer(roots)] => {
                    let roots = roots.cast_unsigned();
                    tables.push(Table {
                        name: name.clone(),
                        id: TableId::Stored(roots as PageNo),
                        columns: Vec::new(),
                        indexes: Vec::new(),
                        values: (roots >> 32) as PageNo,
                        key,
                    });
                }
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
                    build,
                    primary @ ..,
                ] if matches!(primary, [] | [Value::Boolean(_)]) => {
                    let index = Index {
                        name: match name {
                            Value::Text(name) => Some(name.clone()),
                            _ => None,
                        },
                        root: decode_root(*root)?,
                        columns: Vec::new(),
                        unique: *unique,
                        primary: *primary == [Value::Boolean(true)],
                        build: Build::decode(build)?,
                        key,
                        dropped: false,
                    };
                    indexes.push((TableId::Stored(decode_root(*table)?), index));
                }
                [Value::Integer(column)] => {
                    let (_, index) = indexes.last_mut().ok_or_else(damaged)?;
                    let column = usize::try_from(*column).map_err(|_| damaged())?;
                    index.columns.push(column);
                    // Removing the index relies on this.
                    if key - index.key != index.columns.len() as u64 {
                        return Err(damaged());
                    }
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
        let tables = tables
            .into_iter()
            .map(|t| (t.name.clone(), Arc::new(t)))
            .collect();
        Ok(Catalog {
            tables,
            version: pager.schema_version(),
            uncommitted: Vec::new(),
            created: None,
            dropped: HashSet::new(),
        })
    }

    /// Whether the definitions in the file are the ones that this has, leaving
    /// aside what was created and dropped since the last commit.
    pub fn is_current(&self, pager: &Pager) -> bool {
        self.version == pager.schema_version()
    }

    /// Reads the definitions as of the newest commit, if they aren't the ones
    /// that this has. To be called after [`Pager::look_for_changes`].
    fn newest(&self, pager: &mut Pager) -> Result<Option<Catalog>> {
        pager.show_written();
        let newest = match self.is_current(pager) {
            true => Ok(None),
            false => Catalog::load(pager).map(Some),
        };
        pager.show_snapshot();
        newest
    }

    /// Writes the changes of definitions since the last commit, and gives new
    /// tables and indexes root pages. If this or the commit fails,
    /// [`Catalog::rollback`] has to follow.
    pub fn apply(&mut self, pager: &mut Pager) -> Result<()> {
        for name in &self.uncommitted {
            let table = self.tables.get_mut(name).ok_or_else(damaged)?;
            let table = Arc::make_mut(table);
            let root = btree::create::<u64>(pager)?;
            table.id = TableId::Stored(root);
            let entries = encode_table(name, root, 0, &table.columns)?;
            table.key = changes::append(pager, pager.catalog_root(), &entries)?;
            for index in &mut table.indexes {
                add_index(pager, root, index)?;
            }
            pager.schema_changed();
        }
        for name in &self.dropped {
            let table = self.tables.get(name).ok_or_else(damaged)?;
            for index in table.indexes.iter().filter(|index| index.dropped) {
                remove_index(pager, index)?;
            }
        }
        if let Some((table, name)) = &self.created {
            let table = self.tables.get_mut(table).ok_or_else(damaged)?;
            let table = Arc::make_mut(table);
            let TableId::Stored(root) = table.id else {
                return Err(damaged());
            };
            for index in &mut table.indexes {
                if !index.dropped && index.name.as_ref() == Some(name) {
                    add_index(pager, root, index)?;
                }
            }
        }
        Ok(())
    }

    /// Whether any definitions have changed since the last commit.
    pub fn has_changes(&self) -> bool {
        !self.uncommitted.is_empty() || self.created.is_some() || !self.dropped.is_empty()
    }

    /// The name of an index that was created since the last commit. It is empty,
    /// and has to be built.
    pub fn created_index(&self) -> Option<&str> {
        self.created.as_ref().map(|(_, name)| &name[..])
    }

    /// To be called when the pager has committed what [`Catalog::apply`] wrote,
    /// with the version of the definitions. This must have all others.
    pub fn commit(&mut self, version: u32) {
        self.version = version;
        self.uncommitted.clear();
        self.created = None;
        for name in self.dropped.drain() {
            if let Some(table) = self.tables.get_mut(&name).map(Arc::make_mut) {
                table.indexes.retain(|index| !index.dropped);
            }
        }
    }

    /// Forgets what was created and dropped since the last commit.
    pub fn rollback(&mut self) {
        for name in self.uncommitted.drain(..) {
            self.tables.remove(&name);
        }
        if let Some((table, name)) = self.created.take()
            && let Some(table) = self.tables.get_mut(&table).map(Arc::make_mut)
        {
            let is_new = |index: &Index| !index.dropped && index.name.as_ref() == Some(&name);
            table.indexes.retain(|index| !is_new(index));
        }
        for name in self.dropped.drain() {
            if let Some(table) = self.tables.get_mut(&name).map(Arc::make_mut) {
                for index in &mut table.indexes {
                    index.dropped = false;
                }
            }
        }
    }

    /// Finds an index by its name, and the table that it is for.
    pub fn index(&self, name: &str) -> Option<(&Table, &Index)> {
        self.tables().find_map(|table| {
            let mut indexes = table.indexes.iter();
            let index =
                indexes.find(|index| index.name.as_deref() == Some(name) && !index.dropped)?;
            Some((table, index))
        })
    }

    /// The names of the indexes that somebody has begun to build.
    pub fn unfinished_indexes(&self) -> Vec<String> {
        let indexes = self.tables.values().flat_map(|table| &table.indexes);
        let unfinished = indexes.filter(|index| index.build != Build::Finished);
        unfinished.filter_map(|index| index.name.clone()).collect()
    }

    /// Claims the name of an index, before the transaction changes what it
    /// stands for. Waits if another transaction has done that, and fails if it
    /// was committed since the snapshot. An index that is still being built has
    /// its name claimed all the time.
    fn claim_index(&self, pager: &mut Pager, name: &str) -> Result<()> {
        // Names of tables have no spaces.
        let key = changes::hash(format!("index {name}").as_bytes());
        pager.claim(pager.catalog_root(), &[key])?;
        if !pager.look_for_changes()? {
            return Ok(());
        }
        if let Some(newest) = self.newest(pager)? {
            let found = |catalog: &Catalog| {
                let found = catalog.index(name);
                found.map(|(table, index)| (table.id, index.clone()))
            };
            if found(&newest) != found(self) {
                pager.settle()?;
                return Err(Error::Conflict(
                    "another transaction has created or dropped the same index".into(),
                ));
            }
        }
        Ok(())
    }

    /// Whether an index, which this snapshot has, is still there as of the newest
    /// commit. To be called after [`Pager::look_for_changes`].
    pub fn still_has(&self, pager: &mut Pager, index: &Index) -> Result<bool> {
        let Some(newest) = self.newest(pager)? else {
            return Ok(true);
        };
        let mut tables = newest.tables.values();
        Ok(tables.any(|table| table.indexes.contains(index)))
    }

    /// Adds an empty index, which has to be built once this is committed, and
    /// keeps its name claimed. If a session was killed while it was building one
    /// with the same name, this takes its place.
    pub fn create_index(
        &mut self,
        pager: &mut Pager,
        name: String,
        table: String,
        columns: &[String],
        unique: bool,
    ) -> Result<()> {
        let index = Index {
            name: Some(name.clone()),
            unique,
            build: Build::To(0),
            ..self.table(&table)?.new_index(columns)?
        };
        let exists = self.index(&name);
        if exists.is_some_and(|(_, index)| index.build == Build::Finished) {
            return Err(Error::Semantic(format!("index '{name}' already exists")));
        }
        btree::check_size(&encode_index(0, &index, index.build)?)?;
        self.claim_index(pager, &name)?;
        self.mark_dropped(&name);
        if let Some(table) = self.tables.get_mut(&table).map(Arc::make_mut) {
            table.indexes.push(index);
        }
        self.created = Some((table, name));
        Ok(())
    }

    /// Drops an index. This also works for an unfinished one, if nobody is
    /// building it any more.
    pub fn drop_index(&mut self, pager: &mut Pager, name: &str) -> Result<()> {
        if self.index(name).is_none() {
            return Err(Error::Semantic(format!("there is no index '{name}'")));
        }
        self.claim_index(pager, name)?;
        self.mark_dropped(name);
        Ok(())
    }

    fn mark_dropped(&mut self, name: &str) {
        for table in self.tables.values_mut() {
            let table = Arc::make_mut(table);
            for index in &mut table.indexes {
                if index.name.as_deref() == Some(name) {
                    index.dropped = true;
                    self.dropped.insert(table.name.clone());
                }
            }
        }
    }

    /// All tables, in no particular order.
    pub fn tables(&self) -> impl Iterator<Item = &Table> {
        self.tables.values().map(|table| &**table)
    }

    pub fn table(&self, name: &str) -> Result<&Arc<Table>> {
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
                    .map(|table| &**table)
            }
            TableId::Stored(_) => self.tables().find(|table| table.id == id),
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
        if columns.len() > MAX_COLUMNS {
            return Err(Error::Limit(format!(
                "table '{name}' has {} columns, but the most allowed is {MAX_COLUMNS}",
                columns.len()
            )));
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
            values: 0,
            key: 0,
        };
        if keys.iter().filter(|key| key.primary).count() > 1 {
            return Err(Error::Semantic(format!(
                "table '{name}' has more than one primary key"
            )));
        }
        for key in keys {
            let index = Index {
                primary: key.primary,
                ..table.new_index(&key.columns)?
            };
            if key.primary {
                for &column in &index.columns {
                    table.columns[column].not_null = true;
                }
            }
            table.indexes.push(index);
        }

        // The root page isn't known yet, but any takes up the same space.
        for entry in encode_table(&name, 0, 0, &table.columns)? {
            btree::check_size(&entry)?;
        }

        // The catalog's rows are never claimed for anything else. Two names
        // with the same hash only make one transaction wait for no reason.
        pager.claim(pager.catalog_root(), &[changes::hash(name.as_bytes())])?;
        if pager.look_for_changes()?
            && let Some(newest) = self.newest(pager)?
            && newest.tables.contains_key(&name)
        {
            pager.settle()?;
            return Err(Error::Conflict(
                "another transaction has created a table with the same name".into(),
            ));
        }

        self.uncommitted.push(name.clone());
        self.tables.insert(name, Arc::new(table));
        Ok(())
    }
}

/// The most columns that a table can have, as in PostgreSQL.
const MAX_COLUMNS: usize = 1600;

/// The rows of the catalog that define a table. `values` is the root of the tree
/// for its large values.
fn encode_table(
    name: &str,
    root: PageNo,
    values: PageNo,
    columns: &[Column],
) -> Result<Vec<Vec<u8>>> {
    // Both are in one number, so that the entry always has the same length. Older
    // versions have a 0 in the upper half.
    let roots = u64::from(values) << 32 | u64::from(root);
    let table = [
        Value::Text(name.to_string()),
        Value::Integer(roots.cast_signed()),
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

/// The first of the rows of the catalog that define an index. `table` is the
/// root page of its table.
fn encode_index(table: PageNo, index: &Index, build: Build) -> Result<Vec<u8>> {
    row::encode(&[
        index.name.clone().map_or(Value::Null, Value::Text),
        Value::Integer(i64::from(table)),
        Value::Integer(i64::from(index.root)),
        Value::Boolean(index.unique),
        build.encode(),
        Value::Boolean(index.primary),
    ])
}

/// Gives an index a root page, and adds it to the catalog in the file. `table`
/// is the root page of its table.
fn add_index(pager: &mut Pager, table: PageNo, index: &mut Index) -> Result<()> {
    index.root = btree::create::<Vec<u8>>(pager)?;
    let mut entries = vec![encode_index(table, index, index.build)?];
    for &column in &index.columns {
        entries.push(row::encode(&[Value::Integer(column as i64)])?);
    }
    index.key = changes::append(pager, pager.catalog_root(), &entries)?;
    pager.schema_changed();
    Ok(())
}

/// Frees the pages of an index, and takes it out of the catalog in the file.
pub fn remove_index(pager: &mut Pager, index: &Index) -> Result<()> {
    btree::destroy::<Vec<u8>>(pager, index.root)?;
    for key in index.key..=index.key + index.columns.len() as u64 {
        btree::remove(pager, pager.catalog_root(), &key)?;
    }
    pager.schema_changed();
    Ok(())
}

/// Saves where the large values of a table are.
pub fn set_values(pager: &mut Pager, table: &Table, values: PageNo) -> Result<()> {
    let TableId::Stored(root) = table.id else {
        return Err(damaged());
    };
    let entry = encode_table(&table.name, root, values, &[])?.remove(0);
    btree::replace(pager, pager.catalog_root(), &table.key, &entry)?;
    pager.schema_changed();
    Ok(())
}

/// Saves how far an index has been built.
pub fn set_build(pager: &mut Pager, table: &Table, index: &Index, build: Build) -> Result<()> {
    let TableId::Stored(root) = table.id else {
        return Err(damaged());
    };
    let entry = encode_index(root, index, build)?;
    btree::replace(pager, pager.catalog_root(), &index.key, &entry)?;
    pager.schema_changed();
    Ok(())
}

/// Reads how far an index has been built.
pub fn read_build(pager: &mut Pager, index: &Index) -> Result<Build> {
    let entry = btree::get(pager, pager.catalog_root(), &index.key)?;
    let entry = row::decode(entry.ok_or_else(damaged)?)?;
    Build::decode(entry.get(4).ok_or_else(damaged)?)
}

fn decode_root(root: i64) -> Result<PageNo> {
    PageNo::try_from(root).map_err(|_| damaged())
}

fn encode_type(data_type: DataType) -> i64 {
    match data_type {
        DataType::Integer => 1,
        DataType::Text => 2,
        DataType::Boolean => 3,
        DataType::Real => 4,
        DataType::Decimal(digits) => {
            let Digits { precision, scale } = digits.expect("a column has limits");
            5 | i64::from(precision) << 8 | i64::from(scale) << 16
        }
        DataType::Blob => 6,
        DataType::Date => 7,
        DataType::Timestamp => 8,
    }
}

fn decode_type(code: i64) -> Result<DataType> {
    match code {
        1 => Ok(DataType::Integer),
        2 => Ok(DataType::Text),
        3 => Ok(DataType::Boolean),
        4 => Ok(DataType::Real),
        6 => Ok(DataType::Blob),
        7 => Ok(DataType::Date),
        8 => Ok(DataType::Timestamp),
        _ if code & 255 == 5 => {
            let (precision, scale) = (code >> 8 & 255, code >> 16);
            if !(1..=38).contains(&precision) || !(0..=precision).contains(&scale) {
                return Err(damaged());
            }
            Ok(DataType::Decimal(Some(Digits {
                precision: precision as u8,
                scale: scale as u8,
            })))
        }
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
            ..Index::sample(root, columns, false)
        }
    }

    /// The rows of an index in the catalog.
    fn encode(table: PageNo, index: &Index) -> Vec<Vec<u8>> {
        let mut entries = vec![encode_index(table, index, index.build).unwrap()];
        for &column in &index.columns {
            entries.push(row::encode(&[Value::Integer(column as i64)]).unwrap());
        }
        entries
    }

    #[test]
    fn indexes_are_found_again() {
        let (disk, [a, b]) = disk_with_tables();
        let with_build = |build, index| Index { build, ..index };
        let first = Index {
            unique: true,
            ..index(None, 20, &[1, 0])
        };
        let second = with_build(Build::To(u64::MAX), index(Some("i"), 21, &[0]));
        let third = with_build(Build::Failed, index(None, 22, &[1]));
        let other = index(Some("j"), 23, &[1]);
        // Those of one table don't have to be next to each other.
        for (table, index) in [(a, &first), (b, &other), (a, &second), (a, &third)] {
            append(&disk, &encode(table, index));
        }

        let mut pager = open(&disk);
        let catalog = Catalog::load(&mut pager).unwrap();
        let indexes = |table: &str| {
            let indexes = catalog.tables[table].indexes.iter().cloned();
            indexes
                .map(|index| Index { key: 0, ..index })
                .collect::<Vec<_>>()
        };
        assert_eq!(indexes("a"), [first, second, third]);
        assert_eq!(indexes("b"), [other]);
    }

    #[test]
    fn damaged_indexes_are_noticed() {
        let (good, [a, _]) = disk_with_tables();
        let fine = || encode(a, &index(Some("i"), 20, &[0]));
        let cases = [
            ("no such table", encode(20, &index(None, 20, &[0]))),
            ("no columns", encode(a, &index(None, 20, &[]))),
            ("no such column", encode(a, &index(None, 20, &[0, 2]))),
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

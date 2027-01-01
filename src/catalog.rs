//! Table definitions.
//!
//! Every table, index and foreign key has a number that is never used again, unlike the root
//! page, which something else can have once it is dropped. They are given by
//! counting from 1, and 0 stands for the catalog itself.
//!
//! The catalog is a B+tree of rows. A table is a row with its name, its root
//! pages, and its number. The root pages are in one number, with that of its
//! large values, or 0 if it has none, in the upper half. It is followed by a row
//! for each column with its name, type, whether it is `NOT NULL`, the SQL of its
//! default or `NULL`, and what it has in rows from before it was added. The last
//! two are left out if there is nothing in them. The name is empty if the column
//! has been dropped. Being spread over rows, a definition can be any size. If one
//! of the columns gets its numbers automatically, this is in place of its default,
//! as `TRUE` for `ALWAYS` and `FALSE` for `BY DEFAULT`. After the columns comes a
//! row with `NULL` and the last number. Commits change that without a new version
//! of the definitions.
//!
//! The rules of the table are next: for each `CHECK`, there is a row with `TRUE`, its
//! name and the SQL of its condition. If that is long, it goes on in rows that have
//! `NULL` in place of the name. Then, for each foreign key, there is a row with
//! `FALSE`, its name, its number, that of the table that it refers to, and what it does when
//! a row there is deleted or changed, as places in [`Action::ALL`], and one for each
//! of its columns with `FALSE`, its position, and the position of the column that it
//! refers to.
//!
//! An index is a row somewhere after its table, with its name or `NULL`, the
//! number of the table, the root page of the index, whether it is unique, how far
//! it has been built, as [`Build`] says, whether it is the table's primary key,
//! and its number. Right after it comes a row for each of its columns, with the
//! column's position in the table.
//!
//! A view is a row with `NULL`, its name and its number. It is followed by rows with
//! `NULL` and a piece of the SQL of its query. Then, for each table in that, there is a
//! row with `NULL`, `TRUE` and the table's number, and one for each column that the table
//! had when the view was created, with `NULL`, its position, its name then, and whether
//! the view uses it. For a view that it uses, there is a row with `NULL` and `FALSE`.
//!
//! The row with the key 0 has the last number that was given. Before version 7
//! of the format, there were no numbers, and tables and indexes from then have
//! their root page as their number. It is left out whenever the two are the same.
//! Before version 6, the row of an index didn't say whether it is the primary key.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::changes::{self, TableId};
use crate::error::{Error, Result};
use crate::rules::Checks;
use crate::sql::ast::{
    Action, Column, ColumnDefault, Condition, Identity, NewCheck, NewForeignKey, Rules, UniqueKey,
};
use crate::sql::{Renamed, parse_condition, parse_default, quoted, rename_in_condition};
use crate::storage::btree::{self, Cursor};
use crate::storage::bulk::{self, Builder};
use crate::storage::entry;
use crate::storage::large::Piece;
use crate::storage::pager::{PageNo, Pager};
use crate::storage::row;
use crate::time::Timestamp;
use crate::value::{DataType, Digits, Value};
use crate::views::{Listed, ListedColumn, Target, View};

#[derive(Clone)]
pub struct Table {
    pub name: String,
    pub id: TableId,
    /// Identifies it for claims, and is 0 until it is committed.
    pub number: u32,
    /// The root page of its tree, or 0 if the transaction has created it and
    /// hasn't been committed.
    pub root: PageNo,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    pub checks: Vec<Check>,
    pub foreign_keys: Vec<ForeignKey>,
    /// The root page of the tree for its large values, or 0 as long as there
    /// haven't been any.
    pub values: PageNo,
    /// The key of its first row in the catalog.
    key: u64,
}

/// A condition that each row of a table has to meet.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub name: String,
    pub condition: Condition,
    /// Whether the current transaction has added it.
    is_new: bool,
}

impl Check {
    /// What follows `CONSTRAINT` in a statement.
    fn definition(&self) -> String {
        format!("{} CHECK ({})", quoted(&self.name), self.condition.sql)
    }

    fn has_column(&self, name: &str) -> bool {
        let mut found = false;
        self.condition
            .expr
            .for_each_column(&mut |column| found |= column.column == name);
        found
    }
}

/// Columns of a table whose values another table has to have too, or the same one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    pub name: String,
    /// Tells it from another that had the same name, and is 0 until it is committed.
    number: u32,
    /// The positions of the columns.
    pub columns: Vec<usize>,
    /// The table that it refers to.
    pub table: TableId,
    /// The position there of what each of the columns refers to. They are in
    /// ascending order, so that all keys for the same columns are alike. There
    /// always is a unique index for them.
    pub others: Vec<usize>,
    pub on_delete: Action,
    pub on_update: Action,
}

impl ForeignKey {
    /// How a statement defines it. `table` is the one that has it.
    pub fn sql(&self, table: &Table, catalog: &Catalog) -> String {
        let (name, others) = match catalog.table_with_id(self.table) {
            Some(other) => (quoted(&other.name), other.names_of(&self.others)),
            None => Default::default(),
        };
        let columns = table.names_of(&self.columns);
        let mut sql = format!("FOREIGN KEY ({columns}) REFERENCES {name} ({others})");
        for (event, action) in [("DELETE", self.on_delete), ("UPDATE", self.on_update)] {
            if action != Action::None {
                sql += &format!(" ON {event} {}", Action::ALL[action as usize].1);
            }
        }
        sql
    }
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
    /// Identifies it for claims, and is 0 until it is committed.
    pub number: u32,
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
            number: root,
            root,
            columns: columns.to_vec(),
            unique,
            primary: false,
            build: Build::Finished,
            key: 0,
            dropped: false,
        }
    }

    /// The number of the index that this one takes the place of when it is finished,
    /// if it is built for that.
    pub fn replaces(&self) -> Option<u32> {
        self.name.as_ref()?.strip_prefix(REPLACES)?.parse().ok()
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
            number: 0,
            root: 0,
            columns,
            indexes,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            values: 0,
            key: 0,
        }
    }

    /// Whether statements can find rows in the file by an index. They can't if it
    /// came with a new column and hasn't been committed.
    pub fn has_entries(&self, index: &Index) -> bool {
        index.is_usable() && (index.number != 0 || matches!(self.id, TableId::New(_)))
    }

    /// Adds what a row lacks that is from before columns were added. Only these
    /// columns get a value, and the others `NULL`.
    pub fn complete(&self, row: &mut Vec<Value>, columns: &[bool]) -> Result<()> {
        for (place, column) in self.columns.iter().enumerate().skip(row.len()) {
            let added = column.added.as_ref();
            let value = added.ok_or_else(|| Error::corrupt("a row has too few columns"))?;
            row.push(match columns[place] {
                true => value.clone(),
                false => Value::Null,
            });
        }
        Ok(())
    }

    /// The place of the column that gets its numbers automatically, if there is one.
    pub fn identity(&self) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| column.identity.is_some())
    }

    /// The key of the row in the catalog with the last of these numbers.
    fn number_key(&self) -> u64 {
        self.key + 1 + self.columns.len() as u64
    }

    /// Whether another version of this table has the same name, columns and rules.
    fn is_same(&self, other: &Table) -> bool {
        self.name == other.name
            && self.columns == other.columns
            && self.checks == other.checks
            && self.foreign_keys == other.foreign_keys
    }

    fn has_new_rules(&self) -> bool {
        self.new_checks().next().is_some() || self.new_foreign_keys().next().is_some()
    }

    /// Those that the transaction has added.
    pub fn new_checks(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|check| check.is_new)
    }

    /// Those that the transaction has added.
    pub fn new_foreign_keys(&self) -> impl Iterator<Item = &ForeignKey> {
        self.foreign_keys.iter().filter(|key| key.number == 0)
    }

    /// The place of an index that keeps the values of exactly these columns unique.
    pub fn unique_index(&self, columns: &[usize]) -> Option<usize> {
        self.indexes.iter().position(|index| {
            index.unique
                && index.is_usable()
                && index.columns.len() == columns.len()
                && index.columns.iter().all(|column| columns.contains(column))
        })
    }

    /// Whether a later version of this table lacks one of its unique indexes.
    fn has_lost_key(&self, newest: &Table) -> bool {
        let keys = self.indexes.iter().filter(|index| index.unique);
        // One that isn't finished is no key yet, and can go at any time.
        let mut keys = keys.filter(|index| index.is_usable());
        keys.any(|key| {
            let mut others = newest.indexes.iter();
            key.number != 0 && !others.any(|other| other.number == key.number)
        })
    }

    /// The statement that creates this table, without its indexes that have a
    /// name.
    pub fn sql(&self, catalog: &Catalog) -> String {
        let foreign_keys = self.foreign_keys.iter().map(|key| {
            let (name, key) = (quoted(&key.name), key.sql(self, catalog));
            format!("CONSTRAINT {name} {key}")
        });
        let rules = self
            .checks
            .iter()
            .map(|check| format!("CONSTRAINT {}", check.definition()))
            .chain(foreign_keys);
        self.sql_with("", rules)
    }

    /// The same for adding the rows that the table has now. The rules that [`Table::late_rules`]
    /// returns are left out. `last` is the last number that was assigned automatically.
    pub fn sql_to_fill(&self, last: i64) -> String {
        let first = match last {
            ..1 => String::new(),
            last => format!(" (START WITH {})", last.cast_unsigned() + 1),
        };
        let checks = self.checks.iter();
        let checks = checks.filter(|check| !check.condition.expr.uses_time());
        self.sql_with(
            &first,
            checks.map(|check| format!("CONSTRAINT {}", check.definition())),
        )
    }

    /// The rules that the rows can't be expected to meet before all tables have theirs: the
    /// foreign keys, and then those that depend on the time, which the rows may never meet
    /// again.
    pub fn late_rules(&self, catalog: &Catalog) -> (Vec<String>, Vec<String>) {
        let add = |rule| format!("ALTER TABLE {} ADD CONSTRAINT {rule}", quoted(&self.name));
        let foreign_keys = self.foreign_keys.iter();
        let foreign_keys = foreign_keys
            .map(|key| add(format!("{} {}", quoted(&key.name), key.sql(self, catalog))));
        let checks = self.checks.iter();
        let checks = checks.filter(|check| check.condition.expr.uses_time());
        let checks = checks.map(|check| add(check.definition()));
        (foreign_keys.collect(), checks.collect())
    }

    fn sql_with(&self, first: &str, rules: impl Iterator<Item = String>) -> String {
        let mut keys: Vec<&Index> = self.indexes.iter().collect();
        keys.retain(|index| index.name.is_none());
        let columns = self.columns.iter().enumerate();
        let columns = columns.filter(|(_, column)| !column.is_dropped());
        let columns = columns.map(|(place, column)| {
            let own = keys.iter().position(|key| key.columns == [place]);
            let own = own.map(|number| keys.remove(number));
            let key = match own {
                Some(key) if key.primary => " PRIMARY KEY",
                Some(_) => " UNIQUE",
                None => "",
            };
            // The primary key says that already.
            let is_primary = own.is_some_and(|key| key.primary) || column.identity.is_some();
            let not_null = if column.not_null && !is_primary {
                " NOT NULL"
            } else {
                ""
            };
            let default = match (&column.default, column.identity) {
                (Some(default), _) => format!(" DEFAULT {}", default.sql),
                (_, Some(Identity::Always)) => format!(" GENERATED ALWAYS AS IDENTITY{first}"),
                (_, Some(Identity::ByDefault)) => {
                    format!(" GENERATED BY DEFAULT AS IDENTITY{first}")
                }
                (None, None) => String::new(),
            };
            let name = quoted(&column.name);
            format!("{name} {}{default}{not_null}{key}", column.data_type)
        });
        let mut lines: Vec<_> = columns.collect();
        lines.extend(keys.iter().map(|key| {
            let kind = if key.primary { "PRIMARY KEY" } else { "UNIQUE" };
            format!("{kind} ({})", self.names_of(&key.columns))
        }));
        lines.extend(rules);
        format!(
            "CREATE TABLE {} (\n  {}\n)",
            quoted(&self.name),
            lines.join(",\n  ")
        )
    }

    /// The statement that creates an index, if it has a name.
    pub fn index_sql(&self, index: &Index) -> Option<String> {
        let name = index.name.as_ref()?;
        let unique = if index.unique { "UNIQUE " } else { "" };
        let columns = self.names_of(&index.columns);
        Some(format!(
            "CREATE {unique}INDEX {} ON {} ({columns})",
            quoted(name),
            quoted(&self.name)
        ))
    }

    pub fn names_of(&self, columns: &[usize]) -> String {
        let names = columns.iter();
        let names = names.map(|&column| quoted(&self.columns[column].name));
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

    /// Adds indexes for these keys.
    fn add_keys(&mut self, keys: Vec<UniqueKey>) -> Result<()> {
        for key in keys {
            let index = Index {
                primary: key.primary,
                ..self.new_index(&key.columns)?
            };
            if key.primary {
                if self.indexes.iter().any(|index| index.primary) {
                    return Err(Error::Semantic(format!(
                        "table '{}' has more than one primary key",
                        self.name
                    )));
                }
                for &column in &index.columns {
                    self.columns[column].not_null = true;
                }
            }
            self.indexes.push(index);
        }
        Ok(())
    }

    /// Adds rules for each row. Those without a name get one, as in PostgreSQL.
    fn add_checks(&mut self, checks: Vec<NewCheck>) -> Result<()> {
        for check in checks {
            let mut columns = Vec::new();
            check.condition.expr.for_each_column(&mut |column| {
                if !columns.contains(&column.column) {
                    columns.push(column.column.clone());
                }
            });
            let end = match &columns[..] {
                [column] => format!("{column}_check"),
                _ => "check".into(),
            };
            let name = self.new_rule_name(check.name, &end)?;
            self.checks.push(Check {
                name,
                condition: check.condition,
                is_new: true,
            });
        }
        // This finds mistakes in them.
        Checks::new(self, Timestamp::now(), |_| true).map(|_| ())
    }

    /// The name of a new rule. If it has none, it gets one that ends like this.
    fn new_rule_name(&self, name: Option<String>, end: &str) -> Result<String> {
        let is_free = |name: &str| {
            self.checks.iter().all(|check| check.name != name)
                && self.foreign_keys.iter().all(|key| key.name != name)
        };
        match name {
            Some(name) if is_free(&name) => Ok(name),
            Some(name) => Err(Error::Semantic(format!(
                "table '{}' already has a rule '{name}'",
                self.name
            ))),
            None => {
                let base = format!("{}_{end}", self.name);
                let others = (1..).map(|number| format!("{base}{number}"));
                let mut names = std::iter::once(base.clone()).chain(others);
                Ok(names.find(|name| is_free(name)).unwrap_or_default())
            }
        }
    }

    /// The table with one more column.
    pub fn with_column(&self, column: Column, rules: Rules) -> Result<Table> {
        self.check_new_column(&column.name)?;
        check_count(&self.name, self.columns.len() + 1)?;
        let mut altered = self.clone();
        altered.columns.push(column);
        check_identity(&altered.columns)?;
        altered.add_keys(rules.keys)?;
        altered.add_checks(rules.checks)?;
        Ok(altered)
    }

    /// Checks that no column has this name.
    fn check_new_column(&self, name: &str) -> Result<()> {
        match self.column_index(name) {
            Ok(_) => Err(Error::Semantic(format!(
                "table '{}' already has a column '{name}'",
                self.name
            ))),
            Err(_) => Ok(()),
        }
    }

    /// A unique index without a name for some columns of this table. It has no
    /// root page yet.
    fn new_index(&self, names: &[String]) -> Result<Index> {
        Ok(Index {
            name: None,
            number: 0,
            root: 0,
            columns: self.places_of(names)?,
            unique: true,
            primary: false,
            build: Build::Finished,
            key: 0,
            dropped: false,
        })
    }

    /// The positions of columns, which have to be different ones.
    fn places_of(&self, names: &[String]) -> Result<Vec<usize>> {
        let mut columns = Vec::with_capacity(names.len());
        for name in names {
            let column = self.column_index(name)?;
            if columns.contains(&column) {
                return Err(Error::Semantic(format!("column '{name}' is listed twice")));
            }
            columns.push(column);
        }
        Ok(columns)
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

#[derive(Clone)]
pub struct Catalog {
    /// Shared, so that a query can keep those that it reads.
    tables: HashMap<String, Arc<Table>>,
    /// None has the name of a table.
    views: HashMap<String, Arc<View>>,
    /// The version of the definitions that this has.
    version: u32,
    /// What was there at the last commit, if the transaction has changed it.
    before: Option<Before>,
    /// How many tables the transaction has created.
    new_tables: usize,
    /// The table of an index that it has created, and the index's name.
    created: Option<(String, String)>,
}

#[derive(Clone)]
struct Before {
    tables: HashMap<String, Arc<Table>>,
    views: HashMap<String, Arc<View>>,
}

/// A view as it is in the file.
struct StoredView {
    name: String,
    number: u32,
    key: u64,
    sql: String,
    /// `None` stands for another view.
    targets: Vec<Option<Listed>>,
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
        // Each with the place of its table, and its name.
        let mut checks: Vec<(usize, String, String)> = Vec::new();
        // Each with the place of its table.
        let mut foreign_keys: Vec<(usize, ForeignKey)> = Vec::new();
        let mut views: Vec<StoredView> = Vec::new();
        // The key after the last row that belongs to a table or view.
        let mut end = 0;
        let root = pager.catalog_root();
        let mut cursor = Cursor::<u64>::new(pager, root)?;
        while let Some((key, entry)) = cursor.next(pager)? {
            match row::decode(entry)?.as_slice() {
                [Value::Integer(_)] if key == LAST_NUMBER => {}
                [Value::Text(name), Value::Integer(roots), number @ ..]
                    if matches!(number, [] | [Value::Integer(_)]) =>
                {
                    let roots = roots.cast_unsigned();
                    let root = roots as PageNo;
                    let number = decode_number(number, root)?;
                    tables.push(Table {
                        name: name.clone(),
                        id: TableId::Stored(number),
                        number,
                        root,
                        columns: Vec::new(),
                        indexes: Vec::new(),
                        checks: Vec::new(),
                        foreign_keys: Vec::new(),
                        values: (roots >> 32) as PageNo,
                        key,
                    });
                    end = key + 1;
                }
                [
                    Value::Text(name),
                    Value::Integer(data_type),
                    Value::Boolean(not_null),
                    rest @ ..,
                ] => {
                    let (default, identity, added) = decode_default(rest)?;
                    let table = tables.last_mut().ok_or_else(damaged)?;
                    table.columns.push(Column {
                        name: name.clone(),
                        data_type: decode_type(*data_type)?,
                        not_null: *not_null,
                        default,
                        identity,
                        added,
                    });
                    // Removing the table relies on this.
                    if key - table.key != table.columns.len() as u64 || key != end {
                        return Err(damaged());
                    }
                    end += 1;
                }
                [Value::Null, Value::Text(name), Value::Integer(number)] => {
                    views.push(StoredView {
                        name: name.clone(),
                        number: u32::try_from(*number).map_err(|_| damaged())?,
                        key,
                        sql: String::new(),
                        targets: Vec::new(),
                    });
                    end = key + 1;
                }
                [Value::Null, rest @ ..]
                    if !matches!(rest, [Value::Integer(_)] | [_, _, _, _, ..]) =>
                {
                    // Removing the view relies on this.
                    let view = views.last_mut().filter(|_| key == end);
                    add_to_view(view.ok_or_else(damaged)?, rest)?;
                    end += 1;
                }
                [Value::Null, Value::Integer(_)] => {
                    let table = tables.last().ok_or_else(damaged)?;
                    if table.identity().is_none() || key != table.number_key() || key != end {
                        return Err(damaged());
                    }
                    end += 1;
                }
                [
                    Value::Boolean(true),
                    name @ (Value::Text(_) | Value::Null),
                    Value::Text(sql),
                ] if key == end => {
                    let table = tables.len().checked_sub(1).ok_or_else(damaged)?;
                    match (name, checks.last_mut()) {
                        (Value::Text(name), _) => checks.push((table, name.clone(), sql.clone())),
                        (_, Some((last, _, start))) if *last == table => start.push_str(sql),
                        _ => return Err(damaged()),
                    }
                    end += 1;
                }
                [
                    Value::Boolean(false),
                    Value::Text(name),
                    Value::Integer(number),
                    Value::Integer(other),
                    Value::Integer(on_delete),
                    Value::Integer(on_update),
                ] if key == end => {
                    let other = u32::try_from(*other).map_err(|_| damaged())?;
                    let key = ForeignKey {
                        name: name.clone(),
                        number: u32::try_from(*number).map_err(|_| damaged())?,
                        columns: Vec::new(),
                        table: TableId::Stored(other),
                        others: Vec::new(),
                        on_delete: decode_action(*on_delete)?,
                        on_update: decode_action(*on_update)?,
                    };
                    let table = tables.len().checked_sub(1).ok_or_else(damaged)?;
                    foreign_keys.push((table, key));
                    end += 1;
                }
                [
                    Value::Boolean(false),
                    Value::Integer(column),
                    Value::Integer(other),
                ] if key == end => {
                    let place = |column: i64| usize::try_from(column).map_err(|_| damaged());
                    let (table, key) = foreign_keys.last_mut().ok_or_else(damaged)?;
                    if *table + 1 != tables.len() {
                        return Err(damaged());
                    }
                    key.columns.push(place(*column)?);
                    key.others.push(place(*other)?);
                    end += 1;
                }
                [
                    name @ (Value::Text(_) | Value::Null),
                    Value::Integer(table),
                    Value::Integer(root),
                    Value::Boolean(unique),
                    build,
                    rest @ ..,
                ] => {
                    let (primary, number) = match rest {
                        [] => (false, rest),
                        [Value::Boolean(primary), number @ ..] => (*primary, number),
                        _ => return Err(damaged()),
                    };
                    let root = decode_root(*root)?;
                    let index = Index {
                        name: match name {
                            Value::Text(name) => Some(name.clone()),
                            _ => None,
                        },
                        number: decode_number(number, root)?,
                        root,
                        columns: Vec::new(),
                        unique: *unique,
                        primary,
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
        for (table, name, sql) in checks {
            let condition = parse_condition(&sql).map_err(|_| damaged())?;
            tables[table].checks.push(Check {
                name,
                condition,
                is_new: false,
            });
        }
        let (mut names, mut numbers) = (HashSet::new(), HashSet::new());
        for (id, index) in indexes {
            if !numbers.insert(index.number) {
                return Err(damaged());
            }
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
        for (table, key) in foreign_keys {
            let other = tables.iter().find(|other| other.id == key.table);
            let other = other.ok_or_else(damaged)?;
            let count = tables[table].columns.len();
            let fits = key.columns.iter().all(|&column| column < count);
            let is_new = numbers.insert(key.number) && key.number != 0;
            if !fits
                || !is_new
                || key.columns.is_empty()
                || other.unique_index(&key.others).is_none()
            {
                return Err(damaged());
            }
            tables[table].foreign_keys.push(key);
        }
        let mut by_name = HashMap::new();
        for table in tables {
            let is_new = numbers.insert(table.number);
            let other = by_name.insert(table.name.clone(), Arc::new(table));
            if !is_new || other.is_some() {
                return Err(damaged());
            }
        }
        let mut views_by_name = HashMap::new();
        for stored in views {
            let view = load_view(stored, &by_name, &views_by_name)?;
            if !numbers.insert(view.number) {
                return Err(damaged());
            }
            views_by_name.insert(view.name.clone(), Arc::new(view));
        }
        Ok(Catalog {
            tables: by_name,
            views: views_by_name,
            version: pager.schema_version(),
            before: None,
            new_tables: 0,
            created: None,
        })
    }

    /// Whether the definitions in the file are the ones that this has, leaving
    /// aside what was created and dropped since the last commit.
    pub fn is_current(&self, pager: &Pager) -> bool {
        self.version == pager.schema_version()
    }

    /// Reads the definitions as of the newest commit, if they aren't the ones
    /// that this has. To be called after [`Pager::look_for_changes`].
    pub fn newest(&self, pager: &mut Pager) -> Result<Option<Catalog>> {
        pager.show_written();
        let newest = match self.is_current(pager) {
            true => Ok(None),
            false => Catalog::load(pager).map(Some),
        };
        pager.show_snapshot();
        newest
    }

    /// The tables to change, with a copy of what they are now if this is the
    /// transaction's first change.
    fn change(&mut self) -> &mut HashMap<String, Arc<Table>> {
        self.keep_before();
        &mut self.tables
    }

    fn keep_before(&mut self) {
        self.before.get_or_insert_with(|| Before {
            tables: self.tables.clone(),
            views: self.views.clone(),
        });
    }

    /// The tables as of the snapshot.
    fn snapshot(&self) -> &HashMap<String, Arc<Table>> {
        let before = self.before.as_ref();
        before.map_or(&self.tables, |before| &before.tables)
    }

    /// The views as of the snapshot.
    fn snapshot_views(&self) -> &HashMap<String, Arc<View>> {
        let before = self.before.as_ref();
        before.map_or(&self.views, |before| &before.views)
    }

    /// Writes the changes of definitions since the last commit, and gives new
    /// tables and indexes root pages and numbers. `newest` has the definitions as
    /// of the newest commit, if they aren't the ones of the snapshot. If this or
    /// the commit fails, [`Catalog::rollback`] has to follow.
    pub fn apply(&mut self, pager: &mut Pager, newest: Option<&Catalog>) -> Result<()> {
        let new_views = self.number_tables(pager)?;
        let Some(before) = &self.before else {
            return Ok(());
        };
        let newest_views = newest.map_or(&before.views, |newest| &newest.views);
        for (name, view) in &before.views {
            let is_it = |other: &&Arc<View>| other.number == view.number;
            if self.views.get(name).filter(is_it).is_none() {
                let newest = newest_views.get(name).filter(is_it);
                remove_view(pager, newest.ok_or_else(table_has_changed)?)?;
            }
        }
        let before = &before.tables;
        let newest = newest.map_or(before, |newest| &newest.tables);
        let newest: BTreeMap<_, _> = newest.values().map(|table| (table.id, table)).collect();
        let now: BTreeMap<_, _> = self
            .tables
            .values()
            .map(|table| (table.id, table))
            .collect();
        let before: BTreeMap<_, _> = before.values().map(|table| (table.id, table)).collect();

        let mut altered = Vec::new();
        for (&id, table) in &before {
            let now = now.get(&id);
            let dropped = table.indexes.iter().map(|index| index.number);
            let dropped: HashSet<u32> = match now {
                None => dropped.collect(),
                Some(now) => {
                    let indexes = now.indexes.iter().filter(|index| index.dropped);
                    indexes.map(|index| index.number).collect()
                }
            };
            let is_same = now.is_some_and(|now| {
                let names = |table: &Table| {
                    let old = table.indexes.iter().filter(|index| index.number != 0);
                    old.map(|index| index.name.clone()).collect::<Vec<_>>()
                };
                now.is_same(table) && names(now) == names(table)
            });
            if is_same && dropped.is_empty() {
                continue;
            }
            // Others may have given it a tree for large values, for example.
            let newest = newest.get(&id).ok_or_else(table_has_changed)?;
            let known: HashSet<u32> = table.indexes.iter().map(|index| index.number).collect();
            let loses_column = now.is_none_or(|now| {
                let mut columns = now.columns.iter().zip(&table.columns);
                columns.any(|(now, before)| now.is_dropped() && !before.is_dropped())
            });
            for index in &newest.indexes {
                if dropped.contains(&index.number) {
                    remove_index(pager, index)?;
                } else if loses_column && !known.contains(&index.number) {
                    // It may have the column, and somebody may be building it.
                    return Err(table_has_changed());
                }
            }
            match now {
                None => remove_table(pager, newest)?,
                Some(now) if !is_same => {
                    let key = replace_table(pager, table, newest, now)?;
                    altered.push((now.name.clone(), key, newest.values));
                }
                Some(_) => {}
            }
        }

        let mut new = Vec::new();
        for (id, table) in now {
            if let Some(before) = before.get(&id) {
                if table.indexes.iter().all(|index| index.number != 0) {
                    continue;
                }
                // The index needs its columns to be there.
                if !newest.get(&id).is_some_and(|newest| newest.is_same(before)) {
                    return Err(table_has_changed());
                }
            }
            new.push(table.name.clone());
        }
        for (name, key, values) in altered {
            let table = self.tables.get_mut(&name).ok_or_else(damaged)?;
            let table = Arc::make_mut(table);
            (table.key, table.values) = (key, values);
        }
        for name in new {
            let table = self.tables.get_mut(&name).ok_or_else(damaged)?;
            let table = Arc::make_mut(table);
            if table.root == 0 {
                add_table(pager, table)?;
            }
            for index in &mut table.indexes {
                if index.number == 0 {
                    add_index(pager, table.number, index)?;
                }
            }
        }
        for view in new_views {
            let key = changes::append(pager, pager.catalog_root(), &encode_view(&view)?)?;
            pager.schema_changed();
            let view = View { key, ..view };
            self.views.insert(view.name.clone(), Arc::new(view));
        }
        Ok(())
    }

    /// Gives the tables and foreign keys that the transaction has created their numbers.
    /// They keep their ids until [`Catalog::commit`]. Returns its views, which also have
    /// numbers now, in the order in which they were created.
    fn number_tables(&mut self, pager: &mut Pager) -> Result<Vec<View>> {
        let new = self.tables().filter(|table| table.number == 0);
        let mut new: Vec<_> = new.map(|table| (table.id, table.name.clone())).collect();
        new.sort_unstable();
        let mut numbers = HashMap::new();
        for (id, name) in new {
            let table = self.tables.get_mut(&name).ok_or_else(damaged)?;
            let table = Arc::make_mut(table);
            table.number = new_number(pager)?;
            numbers.insert(id, TableId::Stored(table.number));
        }
        for table in self.tables.values_mut() {
            if table.new_foreign_keys().next().is_some() {
                let keys = Arc::make_mut(table).foreign_keys.iter_mut();
                for key in keys.filter(|key| key.number == 0) {
                    key.number = new_number(pager)?;
                    key.table = *numbers.get(&key.table).unwrap_or(&key.table);
                }
            }
        }
        let mut views: Vec<_> = self.views().into_iter().collect();
        views.retain(|view| view.number == 0);
        let views = views.into_iter().map(|view| {
            let view = view.with_tables(&|id| *numbers.get(&id).unwrap_or(&id))?;
            Ok(View {
                number: new_number(pager)?,
                ..view
            })
        });
        views.collect()
    }

    /// The foreign keys that refer to a table, each with the table that has it.
    pub fn references_to(&self, table: TableId) -> impl Iterator<Item = (&Table, &ForeignKey)> {
        references(&self.tables, table)
    }

    /// The same definitions, for reading what the newest commit has: it can have the
    /// first large value of a table, and indexes that were built again.
    pub fn with_newest_roots(&self, newest: &Catalog) -> Catalog {
        let mut catalog = self.clone();
        for table in catalog.tables.values_mut() {
            let Some(newest) = newest.table_with_id(table.id) else {
                continue;
            };
            let table = Arc::make_mut(table);
            table.values = newest.values;
            for index in &mut table.indexes {
                let mut others = newest.indexes.iter();
                if let Some(other) = others.find(|other| other.number == index.number) {
                    index.root = other.root;
                }
            }
        }
        catalog
    }

    /// The tables to which the transaction has added rules, and how many columns each
    /// had before.
    pub fn with_new_rules(&self) -> impl Iterator<Item = (&Table, usize)> {
        let tables = self.tables().filter(|table| table.has_new_rules());
        tables.map(|table| {
            let mut before = self.snapshot().values();
            let before = before.find(|before| before.id == table.id);
            (table, before.map_or(0, |before| before.columns.len()))
        })
    }

    /// Whether a newer version has foreign keys that refer to a table, and that the
    /// snapshot doesn't have.
    fn has_new_reference(&self, newest: &Catalog, table: TableId) -> bool {
        let mut new = newest.references_to(table);
        new.any(|(from, key)| {
            let mut known = references(self.snapshot(), table);
            !known.any(|(other, known)| other.id == from.id && known == key)
        })
    }

    /// Whether any definitions have changed since the last commit.
    pub fn has_changes(&self) -> bool {
        self.before.is_some()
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
        if self.before.take().is_some() {
            for table in self.tables.values_mut() {
                if matches!(table.id, TableId::New(_))
                    || table.has_new_rules()
                    || table.indexes.iter().any(|i| i.dropped)
                {
                    let table = Arc::make_mut(table);
                    table.id = TableId::Stored(table.number);
                    table.indexes.retain(|index| !index.dropped);
                    for check in &mut table.checks {
                        check.is_new = false;
                    }
                }
            }
        }
        self.new_tables = 0;
        self.created = None;
    }

    /// Forgets what was created and dropped since the last commit.
    pub fn rollback(&mut self) {
        if let Some(before) = self.before.take() {
            (self.tables, self.views) = (before.tables, before.views);
        }
        self.new_tables = 0;
        self.created = None;
    }

    /// Finds an index by its name, and the table that it is for.
    pub fn index(&self, name: &str) -> Option<(&Table, &Index)> {
        find_index(self.tables.values(), name)
    }

    /// Whether a table is still the same as in the snapshot as far as its rows are
    /// concerned, and hasn't been dropped. It isn't if a new foreign key refers to it,
    /// because the transaction hasn't paid attention to that.
    pub fn is_unaltered(&self, table: TableId, newest: &Catalog) -> bool {
        let is_it = |other: &&Arc<Table>| other.id == table;
        match (
            self.snapshot().values().find(is_it),
            newest.tables.values().find(is_it),
        ) {
            (Some(known), Some(other)) => {
                known.is_same(other) && !self.has_new_reference(newest, table)
            }
            // Nobody else knows a new one.
            (None, _) => true,
            (Some(_), None) => false,
        }
    }

    /// The names of the indexes that somebody has begun to build.
    pub fn unfinished_indexes(&self) -> Vec<String> {
        let indexes = self.tables.values().flat_map(|table| &table.indexes);
        let unfinished = indexes.filter(|index| index.build != Build::Finished);
        unfinished.filter_map(|index| index.name.clone()).collect()
    }

    /// Claims the name of a table, before the transaction changes what it stands
    /// for. Waits if another transaction has done that, and fails if it was
    /// committed since the snapshot.
    fn claim_table(&self, pager: &mut Pager, name: &str) -> Result<()> {
        // Two names with the same hash only make one transaction wait for no
        // reason.
        pager.claim(CATALOG, &[changes::hash(name.as_bytes())])?;
        if !pager.look_for_changes()? {
            return Ok(());
        }
        if let Some(newest) = self.newest(pager)? {
            let is_same = match (newest.tables.get(name), self.snapshot().get(name)) {
                (Some(newest), Some(known)) => newest.id == known.id && newest.is_same(known),
                (None, None) => true,
                _ => false,
            };
            let number = |views: &HashMap<String, Arc<View>>| {
                let view = views.get(name);
                view.map(|view| view.number)
            };
            if !is_same || number(&newest.views) != number(self.snapshot_views()) {
                pager.settle()?;
                return Err(Error::Conflict(
                    "another transaction has created, dropped or altered a table or view \
                     with the same name"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// Claims the name of a table because of what refers to it, or is going to. Waits
    /// and fails like [`Catalog::claim_table`], and also if one of its unique indexes
    /// is gone by now. If `is_needed` says that nothing else may refer to it, it fails
    /// if there is something new.
    fn claim_references(&self, pager: &mut Pager, table: &Table, is_needed: bool) -> Result<()> {
        // Nobody else knows a new one.
        let TableId::Stored(_) = table.id else {
            return Ok(());
        };
        self.claim_table(pager, &table.name)?;
        if !pager.look_for_changes()? {
            return Ok(());
        }
        let Some(newest) = self.newest(pager)? else {
            return Ok(());
        };
        let has_lost_key = match newest.table_with_id(table.id) {
            Some(newest) => table.has_lost_key(newest),
            None => true,
        };
        if has_lost_key || is_needed && self.has_new_reference(&newest, table.id) {
            pager.settle()?;
            return Err(table_has_changed());
        }
        Ok(())
    }

    /// Makes sure that a table or view, whose name has been claimed, isn't used by a view
    /// that the snapshot doesn't have.
    fn check_new_views(&self, pager: &mut Pager, uses: &dyn Fn(&View) -> bool) -> Result<()> {
        if !pager.look_for_changes()? {
            return Ok(());
        }
        let Some(newest) = self.newest(pager)? else {
            return Ok(());
        };
        let known: HashSet<u32> = self.snapshot_views().values().map(|v| v.number).collect();
        let mut new = newest.views.values();
        if new.any(|view| !known.contains(&view.number) && uses(view)) {
            pager.settle()?;
            return Err(Error::Conflict(
                "another transaction has created a view that uses the same table or view".into(),
            ));
        }
        Ok(())
    }

    /// Adds foreign keys to a table, which isn't in the catalog yet with its other
    /// changes.
    fn add_foreign_keys(&self, table: &mut Table, keys: Vec<NewForeignKey>) -> Result<()> {
        for key in keys {
            let other = match key.table == table.name {
                true => &*table,
                false => self.table(&key.table)?,
            };
            let columns = table.places_of(&key.columns)?;
            let others = match &key.others {
                Some(names) => other.places_of(names)?,
                None => {
                    let primary = other.indexes.iter().find(|index| index.primary);
                    let primary = primary.ok_or_else(|| {
                        Error::Semantic(format!(
                            "REFERENCES needs the columns that it refers to, because table '{}' \
                             has no primary key",
                            other.name
                        ))
                    })?;
                    primary.columns.clone()
                }
            };
            if columns.len() != others.len() {
                return Err(Error::Semantic(format!(
                    "a foreign key with {} can't refer to {}",
                    count_columns(columns.len()),
                    count_columns(others.len())
                )));
            }
            for (&column, &place) in columns.iter().zip(&others) {
                let (column, referred) = (&table.columns[column], &other.columns[place]);
                if !is_alike(column.data_type, referred.data_type) {
                    return Err(Error::Semantic(format!(
                        "column '{}' is {} and can't refer to column '{}', which is {}",
                        column.name, column.data_type, referred.name, referred.data_type
                    )));
                }
            }
            if other.unique_index(&others).is_none() {
                return Err(Error::Semantic(format!(
                    "a foreign key has to refer to a primary key or something unique, and table \
                     '{}' has none with exactly these columns: {}",
                    other.name,
                    other.names_of(&others)
                )));
            }
            let id = other.id;
            let name = table.new_rule_name(key.name, &format!("{}_fkey", key.columns.join("_")))?;
            let mut places: Vec<_> = others.into_iter().zip(columns).collect();
            places.sort_unstable();
            let (others, columns) = places.into_iter().unzip();
            table.foreign_keys.push(ForeignKey {
                name,
                number: 0,
                columns,
                table: id,
                others,
                on_delete: key.on_delete,
                on_update: key.on_update,
            });
        }
        Ok(())
    }

    /// Claims the tables that the foreign keys of this one refer to, from the one at
    /// `start` on, so that nobody drops them or their unique indexes meanwhile.
    fn claim_referred(&self, pager: &mut Pager, table: &Table, start: usize) -> Result<()> {
        for key in &table.foreign_keys[start..] {
            let other = match key.table == table.id {
                true => table,
                false => self.table_with_id(key.table).ok_or_else(damaged)?,
            };
            self.claim_references(pager, other, false)?;
        }
        Ok(())
    }

    /// Claims the name of an index, before the transaction changes what it
    /// stands for. Waits if another transaction has done that, and fails if it
    /// was committed since the snapshot. An index that is still being built has
    /// its name claimed all the time.
    fn claim_index(&self, pager: &mut Pager, name: &str) -> Result<()> {
        // If a table has a name like this, others only wait for no reason.
        let key = changes::hash(format!("index {name}").as_bytes());
        pager.claim(CATALOG, &[key])?;
        if !pager.look_for_changes()? {
            return Ok(());
        }
        if let Some(newest) = self.newest(pager)? {
            let found = |tables: &HashMap<String, Arc<Table>>| {
                let found = find_index(tables.values(), name);
                found.map(|(_, index)| (index.number, index.build))
            };
            if found(&newest.tables) != found(self.snapshot()) {
                pager.settle()?;
                return Err(Error::Conflict(
                    "another transaction has created or dropped the same index".into(),
                ));
            }
        }
        Ok(())
    }

    /// The root page that an index, which this snapshot has, has as of the newest
    /// commit, or `None` if it is gone. To be called after [`Pager::look_for_changes`].
    pub fn newest_root(&self, pager: &mut Pager, index: &Index) -> Result<Option<PageNo>> {
        let Some(newest) = self.newest(pager)? else {
            return Ok(Some(index.root));
        };
        let mut indexes = newest.tables().flat_map(|table| &table.indexes);
        let index = indexes.find(|other| other.number == index.number);
        Ok(index.map(|index| index.root))
    }

    /// The last number that rows of a table have got automatically, as of the newest
    /// commit. To be called after [`Pager::look_for_changes`]. Fails if somebody
    /// has dropped the table or the column.
    pub fn last_number(&self, pager: &mut Pager, table: &Table) -> Result<i64> {
        let has_numbers = |other: &&Table| other.id == table.id && other.identity().is_some();
        let mut known = self.snapshot().values().map(|table| &**table);
        let Some(known) = known.find(has_numbers) else {
            // The transaction has just added the column, so nobody else uses it.
            return Ok(0);
        };
        let newest = self.newest(pager)?;
        let table = match &newest {
            None => known,
            Some(newest) => {
                let Some(table) = newest.table_with_id(table.id).filter(has_numbers) else {
                    pager.settle()?;
                    return Err(table_has_changed());
                };
                table
            }
        };
        pager.show_written();
        let last = read_last_number(pager, table);
        pager.show_snapshot();
        last
    }

    /// The same for a table.
    pub fn still_has_table(&self, pager: &mut Pager, table: &Table) -> Result<bool> {
        let newest = self.newest(pager)?;
        Ok(newest.is_none_or(|newest| newest.tables().any(|other| other.id == table.id)))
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
        check_index(&index)?;
        self.claim_index(pager, &name)?;
        self.mark_dropped(&name);
        if let Some(table) = self.change().get_mut(&table).map(Arc::make_mut) {
            table.indexes.push(index);
        }
        self.created = Some((table, name));
        Ok(())
    }

    /// Adds an empty index like the one with this number, whose place it takes once it
    /// has been built. Until then, the old one stays in use. If that is gone by now,
    /// this does nothing.
    pub fn rebuild_index(&mut self, pager: &mut Pager, number: u32) -> Result<()> {
        let mut tables = self.tables.values();
        let found = tables.find_map(|table| {
            let mut indexes = table.indexes.iter();
            let index = indexes.find(|index| index.number == number && index.is_usable());
            Some((table.name.clone(), index?.clone()))
        });
        let Some((table, old)) = found else {
            return Ok(());
        };
        let name = format!("{REPLACES}{number}");
        self.claim_index(pager, &name)?;
        if let Some(name) = &old.name {
            self.claim_index(pager, name)?;
        }
        // Somebody may have been killed while doing the same.
        self.mark_dropped(&name);
        let new = Index {
            name: Some(name.clone()),
            number: 0,
            root: 0,
            primary: false,
            build: Build::To(0),
            key: 0,
            ..old
        };
        if let Some(table) = self.change().get_mut(&table).map(Arc::make_mut) {
            table.indexes.push(new);
        }
        self.created = Some((table, name));
        Ok(())
    }

    /// Drops an index. This also works for an unfinished one, if nobody is
    /// building it any more.
    pub fn drop_index(&mut self, pager: &mut Pager, name: &str) -> Result<()> {
        let Some((table, index)) = self.index(name) else {
            return Err(Error::Semantic(format!("there is no index '{name}'")));
        };
        self.claim_index(pager, name)?;
        if index.unique && index.is_usable() {
            let mut without = table.clone();
            without.indexes.retain(|other| other != index);
            let mut users = self.references_to(table.id);
            if let Some((user, key)) =
                users.find(|(_, key)| without.unique_index(&key.others).is_none())
            {
                return Err(Error::Semantic(format!(
                    "index '{name}' can't be dropped, because the rule '{}' of table '{}' needs it",
                    key.name, user.name
                )));
            }
            self.claim_references(pager, table, true)?;
        }
        self.mark_dropped(name);
        Ok(())
    }

    /// Gives an index another name.
    pub fn rename_index(&mut self, pager: &mut Pager, name: &str, new_name: String) -> Result<()> {
        // Nobody has heard of those that aren't finished.
        let found = self.index(name).filter(|(_, index)| index.is_usable());
        let Some((table, index)) = found else {
            return Err(Error::Semantic(format!("there is no index '{name}'")));
        };
        let other = self.index(&new_name);
        if other.is_some_and(|(_, index)| index.is_usable()) {
            return Err(Error::Semantic(format!(
                "index '{new_name}' already exists"
            )));
        }
        let (table, number) = (table.name.clone(), index.number);
        let renamed = Index {
            name: Some(new_name.clone()),
            ..index.clone()
        };
        check_index(&renamed)?;
        self.claim_index(pager, name)?;
        self.claim_index(pager, &new_name)?;
        self.mark_dropped(&new_name);
        let table = self.change().get_mut(&table).ok_or_else(damaged)?;
        let mut indexes = Arc::make_mut(table).indexes.iter_mut();
        let index = indexes.find(|index| index.number == number);
        *index.ok_or_else(damaged)? = renamed;
        Ok(())
    }

    fn mark_dropped(&mut self, name: &str) {
        let is_it = |index: &Index| index.name.as_deref() == Some(name);
        if self.index(name).is_none() {
            return;
        }
        for table in self.change().values_mut() {
            if table.indexes.iter().any(is_it) {
                let indexes = &mut Arc::make_mut(table).indexes;
                for index in indexes.iter_mut().filter(|index| is_it(index)) {
                    index.dropped = true;
                }
            }
        }
    }

    /// All tables, in no particular order.
    pub fn tables(&self) -> impl Iterator<Item = &Table> {
        self.tables.values().map(|table| &**table)
    }

    pub fn table(&self, name: &str) -> Result<&Arc<Table>> {
        self.tables.get(name).ok_or_else(|| {
            Error::Semantic(match self.views.contains_key(name) {
                true => format!("'{name}' is a view, not a table"),
                false => format!("there is no table '{name}'"),
            })
        })
    }

    pub fn has_table(&self, name: &str) -> bool {
        self.tables.contains_key(name)
    }

    /// A table that a view reads.
    pub fn listed(&self, listed: &Listed) -> Result<&Arc<Table>> {
        let mut tables = self.tables.values();
        let table = tables.find(|table| table.id == listed.table);
        table.ok_or_else(damaged)
    }

    pub fn view(&self, name: &str) -> Option<&Arc<View>> {
        self.views.get(name)
    }

    pub fn has_views(&self) -> bool {
        !self.views.is_empty()
    }

    /// All views, in the order in which they were created.
    pub fn views(&self) -> Vec<&Arc<View>> {
        let mut views: Vec<_> = self.views.values().collect();
        views.sort_unstable_by_key(|view| (view.number == 0, view.key));
        views
    }

    /// Makes sure that nothing has this name.
    fn check_name(&self, name: &str) -> Result<()> {
        let what = match (self.tables.get(name), self.views.get(name)) {
            (None, None) => return Ok(()),
            (Some(_), _) => "table",
            (_, Some(_)) => "view",
        };
        Err(Error::Semantic(format!("{what} '{name}' already exists")))
    }

    /// Adds a view. It waits and fails like [`Catalog::create_table`], and also if
    /// something that it uses is changed or dropped.
    pub fn create_view(&mut self, pager: &mut Pager, view: View) -> Result<()> {
        self.check_name(&view.name)?;
        for entry in encode_view(&view)? {
            check_entry(&entry)?;
        }
        self.claim_table(pager, &view.name)?;
        for target in view.targets() {
            match target {
                Target::View(name) => self.claim_table(pager, name)?,
                Target::Table(listed) if matches!(listed.table, TableId::Stored(_)) => {
                    self.claim_table(pager, &self.listed(listed)?.name)?;
                }
                Target::Table(_) => {}
            }
        }
        let new = self.views.values().filter(|view| view.number == 0);
        let key = new.map(|view| view.key + 1).max().unwrap_or(0);
        self.keep_before();
        let view = View { key, ..view };
        self.views.insert(view.name.clone(), Arc::new(view));
        Ok(())
    }

    /// Drops a view that no other one uses.
    pub fn drop_view(&mut self, pager: &mut Pager, name: &str) -> Result<()> {
        if self.view(name).is_none() {
            return Err(Error::Semantic(match self.has_table(name) {
                true => format!("'{name}' is a table, not a view"),
                false => format!("there is no view '{name}'"),
            }));
        }
        if let Some(user) = self.views().iter().find(|view| view.reads_view(name)) {
            return Err(Error::Semantic(format!(
                "view '{name}' can't be dropped, because the view '{}' uses it",
                user.name
            )));
        }
        self.claim_table(pager, name)?;
        self.check_new_views(pager, &|view| view.reads_view(name))?;
        self.keep_before();
        self.views.remove(name);
        Ok(())
    }

    /// Finds a table by what its changes are kept under.
    pub fn table_with_id(&self, id: TableId) -> Option<&Table> {
        self.tables().find(|table| table.id == id)
    }

    /// Adds a table. It is written to the file by [`Catalog::apply`]. Waits if
    /// another transaction has created one with the same name, and fails if it
    /// was committed since the snapshot.
    pub fn create_table(
        &mut self,
        pager: &mut Pager,
        name: String,
        columns: Vec<Column>,
        rules: Rules,
    ) -> Result<()> {
        self.check_name(&name)?;
        check_count(&name, columns.len())?;
        check_identity(&columns)?;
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
            id: TableId::New(self.new_tables),
            number: 0,
            root: 0,
            columns,
            indexes: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            values: 0,
            key: 0,
        };
        table.add_keys(rules.keys)?;
        table.add_checks(rules.checks)?;
        self.add_foreign_keys(&mut table, rules.foreign_keys)?;
        check_table(&table)?;

        self.claim_table(pager, &name)?;
        self.claim_referred(pager, &table, 0)?;
        self.new_tables += 1;
        self.change().insert(name, Arc::new(table));
        Ok(())
    }

    /// Claims a table before the transaction alters it, unless it has created it.
    /// Returns a copy to change. Waits and fails like [`Catalog::create_table`].
    fn claim_to_alter(&self, pager: &mut Pager, name: &str) -> Result<Table> {
        let table = Table::clone(self.table(name)?);
        if let TableId::Stored(_) = table.id {
            self.claim_table(pager, name)?;
        }
        Ok(table)
    }

    /// Gives a table another name.
    pub fn rename_table(&mut self, pager: &mut Pager, name: &str, new_name: String) -> Result<()> {
        self.table(name)?;
        self.check_name(&new_name)?;
        let mut table = self.claim_to_alter(pager, name)?;
        table.name.clone_from(&new_name);
        for check in &mut table.checks {
            let sql = &check.condition.sql;
            check.condition = rename_in_condition(sql, Renamed::Table, name, &new_name)?;
        }
        check_table(&table)?;
        self.claim_table(pager, &new_name)?;
        self.change().remove(name);
        self.change().insert(new_name, Arc::new(table));
        Ok(())
    }

    /// Gives a column of a table another name.
    pub fn rename_column(
        &mut self,
        pager: &mut Pager,
        table: &str,
        name: &str,
        new_name: String,
    ) -> Result<()> {
        let old = self.table(table)?;
        let place = old.column_index(name)?;
        old.check_new_column(&new_name)?;
        let mut altered = self.claim_to_alter(pager, table)?;
        for check in &mut altered.checks {
            let sql = &check.condition.sql;
            check.condition = rename_in_condition(sql, Renamed::Column, name, &new_name)?;
        }
        altered.columns[place].name = new_name;
        self.replace(altered)
    }

    /// Adds a column to a table. If its value for the rows that are there isn't
    /// known, there mustn't be any.
    pub fn add_column(
        &mut self,
        pager: &mut Pager,
        table: &str,
        column: Column,
        mut rules: Rules,
    ) -> Result<()> {
        // What can't be added isn't claimed.
        let foreign_keys = std::mem::take(&mut rules.foreign_keys);
        let mut altered = self.table(table)?.with_column(column, rules)?;
        let count = altered.foreign_keys.len();
        self.add_foreign_keys(&mut altered, foreign_keys)?;
        self.claim_to_alter(pager, table)?;
        self.claim_referred(pager, &altered, count)?;
        self.replace(altered)
    }

    /// Adds rules to a table. The caller has to check its rows.
    pub fn add_rules(&mut self, pager: &mut Pager, table: &str, rules: Rules) -> Result<()> {
        let mut altered = Table::clone(self.table(table)?);
        let count = altered.foreign_keys.len();
        altered.add_checks(rules.checks)?;
        self.add_foreign_keys(&mut altered, rules.foreign_keys)?;
        self.claim_to_alter(pager, table)?;
        self.claim_referred(pager, &altered, count)?;
        self.replace(altered)
    }

    /// Drops a `CHECK` or foreign key of a table.
    pub fn drop_rule(&mut self, pager: &mut Pager, table: &str, name: &str) -> Result<()> {
        let mut altered = Table::clone(self.table(table)?);
        altered.checks.retain(|check| check.name != name);
        altered.foreign_keys.retain(|key| key.name != name);
        if altered.is_same(self.table(table)?) {
            return Err(Error::Semantic(format!(
                "table '{table}' has no rule '{name}'"
            )));
        }
        self.claim_to_alter(pager, table)?;
        self.replace(altered)
    }

    /// Drops a column of a table, which no key, index or rule may use. Waits if somebody
    /// is building an index with it.
    pub fn drop_column(&mut self, pager: &mut Pager, table: &str, name: &str) -> Result<()> {
        let old = self.table(table)?;
        let place = old.column_index(name)?;
        let indexes = old.indexes.iter().filter(|index| !index.dropped);
        let mut indexes = indexes.filter(|index| index.columns.contains(&place));
        let unfinished = indexes.clone().filter(|index| !index.is_usable());
        let unfinished: Vec<_> = unfinished.filter_map(|index| index.name.clone()).collect();
        if let Some(index) = indexes.find(|index| index.is_usable()) {
            let user = match &index.name {
                Some(name) => format!("index '{name}'"),
                None => "a key".into(),
            };
            return Err(Error::Semantic(format!(
                "column '{name}' can't be dropped, because {user} has it"
            )));
        }
        if let Some(check) = old.checks.iter().find(|check| check.has_column(name)) {
            return Err(Error::Semantic(format!(
                "column '{name}' can't be dropped, because the rule '{}' uses it",
                check.name
            )));
        }
        let mut foreign_keys = old.foreign_keys.iter();
        if let Some(key) = foreign_keys.find(|key| key.columns.contains(&place)) {
            return Err(Error::Semantic(format!(
                "column '{name}' can't be dropped, because the rule '{}' uses it",
                key.name
            )));
        }
        let id = old.id;
        let uses = |view: &View| {
            let mut tables = view.tables();
            tables.any(|listed| listed.table == id && listed.uses(place))
        };
        if let Some(view) = self.views().iter().find(|view| uses(view)) {
            return Err(Error::Semantic(format!(
                "column '{name}' can't be dropped, because the view '{}' uses it",
                view.name
            )));
        }
        if old
            .columns
            .iter()
            .filter(|column| !column.is_dropped())
            .count()
            == 1
        {
            return Err(Error::Semantic(format!(
                "column '{name}' can't be dropped, because it is the only one"
            )));
        }
        self.claim_to_alter(pager, table)?;
        self.check_new_views(pager, &uses)?;
        for name in unfinished {
            self.claim_index(pager, &name)?;
            // Whoever was building it is gone.
            self.mark_dropped(&name);
        }
        let mut altered = self.claim_to_alter(pager, table)?;
        let column = &mut altered.columns[place];
        *column = Column {
            name: String::new(),
            data_type: column.data_type,
            not_null: false,
            default: None,
            identity: None,
            added: column.added.as_ref().map(|_| Value::Null),
        };
        self.replace(altered)
    }

    /// Puts an altered table in the place of what it was.
    fn replace(&mut self, table: Table) -> Result<()> {
        check_table(&table)?;
        self.change().insert(table.name.clone(), Arc::new(table));
        Ok(())
    }

    /// Drops a table and its indexes, and returns what its changes are kept
    /// under. Waits if somebody is building an index for it. Others who have
    /// changed its rows aren't waited for. They notice it when they commit.
    pub fn drop_table(&mut self, pager: &mut Pager, name: &str) -> Result<TableId> {
        let table = Arc::clone(self.table(name)?);
        let others = self.references_to(table.id);
        if let Some((user, key)) = { others }.find(|(user, _)| user.id != table.id) {
            return Err(Error::Semantic(format!(
                "table '{name}' can't be dropped, because the rule '{}' of table '{}' refers to it",
                key.name, user.name
            )));
        }
        if let Some(view) = self.views().iter().find(|view| view.reads_table(table.id)) {
            return Err(Error::Semantic(format!(
                "table '{name}' can't be dropped, because the view '{}' uses it",
                view.name
            )));
        }
        if let TableId::Stored(_) = table.id {
            self.claim_references(pager, &table, true)?;
            self.check_new_views(pager, &|view| view.reads_table(table.id))?;
            for index in table.indexes.iter().filter(|index| !index.dropped) {
                if let Some(name) = &index.name {
                    self.claim_index(pager, name)?;
                }
            }
        }
        self.change().remove(name);
        Ok(table.id)
    }
}

/// What the name of an index starts with that is built to take the place of another,
/// whose number follows. Statements can't have such a name, because theirs are in lower
/// case.
const REPLACES: &str = "REINDEX ";

/// What the names of tables and indexes are claimed under.
const CATALOG: u32 = 0;

/// The key in the catalog of the last number that was given. Others start at 1.
const LAST_NUMBER: u64 = 0;

/// The most columns that a table can have, as in PostgreSQL.
const MAX_COLUMNS: usize = 1600;

/// The foreign keys of these tables that refer to one of them.
fn references(
    tables: &HashMap<String, Arc<Table>>,
    table: TableId,
) -> impl Iterator<Item = (&Table, &ForeignKey)> {
    let keys = tables.values().flat_map(|from| {
        let keys = from.foreign_keys.iter();
        keys.map(move |key| (&**from, key))
    });
    keys.filter(move |(_, key)| key.table == table)
}

/// Whether the same values of these types are also the same in the key of an index.
fn is_alike(a: DataType, b: DataType) -> bool {
    match (a, b) {
        (DataType::Decimal(Some(a)), DataType::Decimal(Some(b))) => a.scale == b.scale,
        _ => a == b,
    }
}

fn count_columns(count: usize) -> String {
    match count {
        1 => "1 column".into(),
        _ => format!("{count} columns"),
    }
}

fn find_index<'t>(
    tables: impl Iterator<Item = &'t Arc<Table>>,
    name: &str,
) -> Option<(&'t Table, &'t Index)> {
    let mut indexes =
        tables.flat_map(|table| table.indexes.iter().map(move |index| (table, index)));
    let found = indexes.find(|(_, index)| index.name.as_deref() == Some(name) && !index.dropped)?;
    Some((found.0, found.1))
}

fn check_count(table: &str, count: usize) -> Result<()> {
    if count <= MAX_COLUMNS {
        return Ok(());
    }
    Err(Error::Limit(format!(
        "table '{table}' has {count} columns, also counting dropped ones, but the most allowed is \
         {MAX_COLUMNS}"
    )))
}

fn check_identity(columns: &[Column]) -> Result<()> {
    match columns
        .iter()
        .filter(|column| column.identity.is_some())
        .count()
    {
        0 | 1 => Ok(()),
        _ => Err(Error::Semantic(
            "a table can have only one column that is GENERATED AS IDENTITY".into(),
        )),
    }
}

/// Makes sure that the definition of a table fits in the catalog. Its number and
/// root page may not be known yet, but any take up the same space, unless they
/// are equal.
fn check_table(table: &Table) -> Result<()> {
    let table = Table {
        number: 1,
        root: 0,
        ..table.clone()
    };
    let entries = encode_table(&table, 0)?;
    entries.iter().try_for_each(|entry| check_entry(entry))
}

fn check_entry(entry: &[u8]) -> Result<()> {
    btree::check_size(entry).map_err(|_| {
        let message = "a name or a default is too long for a definition, which has about 950 bytes \
                       for both";
        Error::Limit(message.into())
    })
}

fn check_index(index: &Index) -> Result<()> {
    let index = Index {
        number: 1,
        root: 0,
        ..index.clone()
    };
    check_entry(&encode_index(0, &index, index.build)?)
}

/// The error for a transaction that needs a table as it was in its snapshot.
pub fn table_has_changed() -> Error {
    Error::Conflict("another transaction has changed or dropped the same table".into())
}

/// A number for a new table or index, which nothing has had before.
fn new_number(pager: &mut Pager) -> Result<u32> {
    let root = pager.catalog_root();
    let last = btree::get(pager, root, &LAST_NUMBER)?;
    let last = last.map(row::decode).transpose()?;
    let old = match last.as_deref() {
        // What is there has its root page as its number, and no number has been
        // given yet.
        None => pager.page_count(),
        Some([Value::Integer(last)]) => u32::try_from(*last).map_err(|_| damaged())?,
        Some(_) => return Err(damaged()),
    };
    let new = old.checked_add(1).ok_or_else(|| {
        Error::Limit("no more tables and indexes can be created in this database".into())
    })?;
    let entry = row::encode(&[Value::Integer(i64::from(new))])?;
    match last {
        Some(_) => btree::replace(pager, root, &LAST_NUMBER, &entry)?,
        None => btree::insert(pager, root, &LAST_NUMBER, &entry)?,
    }
    Ok(new)
}

/// The value for a number in the row of something with this root page, or none.
fn encode_number(number: u32, root: PageNo) -> Option<Value> {
    (number != root).then_some(Value::Integer(i64::from(number)))
}

fn decode_number(value: &[Value], root: PageNo) -> Result<u32> {
    let number = match value {
        [] => root,
        [Value::Integer(number)] => u32::try_from(*number).map_err(|_| damaged())?,
        _ => return Err(damaged()),
    };
    match number {
        CATALOG => Err(damaged()),
        _ => Ok(number),
    }
}

/// The row of the catalog with the last number of a table.
fn encode_last_number(last: i64) -> Result<Vec<u8>> {
    row::encode(&[Value::Null, Value::Integer(last)])
}

/// Saves the last number that rows of a table have, if it is larger than that of
/// the commits before.
pub fn raise_last_number(pager: &mut Pager, table: &Table, last: i64) -> Result<()> {
    if last > read_last_number(pager, table)? {
        let entry = encode_last_number(last)?;
        btree::replace(pager, pager.catalog_root(), &table.number_key(), &entry)?;
    }
    Ok(())
}

/// The last number that rows of a table have got automatically.
pub fn read_last_number(pager: &mut Pager, table: &Table) -> Result<i64> {
    let entry = btree::get(pager, pager.catalog_root(), &table.number_key())?;
    match row::decode(entry.ok_or_else(damaged)?)?[..] {
        [Value::Null, Value::Integer(last)] => Ok(last),
        _ => Err(damaged()),
    }
}

/// The first row of the catalog that defines a table.
fn encode_name(table: &Table) -> Result<Vec<u8>> {
    // Both are in one number, so that the entry always has the same length. Older
    // versions have a 0 in the upper half.
    let roots = u64::from(table.values) << 32 | u64::from(table.root);
    let mut values = vec![
        Value::Text(table.name.clone()),
        Value::Integer(roots.cast_signed()),
    ];
    values.extend(encode_number(table.number, table.root));
    row::encode(&values)
}

/// The rows of the catalog that define a table. `last` is the last number that a
/// row has got automatically.
fn encode_table(table: &Table, last: i64) -> Result<Vec<Vec<u8>>> {
    let mut entries = vec![encode_name(table)?];
    for column in &table.columns {
        let mut values = vec![
            Value::Text(column.name.clone()),
            Value::Integer(encode_type(column.data_type)),
            Value::Boolean(column.not_null),
        ];
        let default = column.default.as_ref();
        let default = default.map(|default| Value::Text(default.sql.clone()));
        let identity = column.identity;
        let identity = identity.map(|identity| Value::Boolean(identity == Identity::Always));
        let default = identity.or(default);
        if default.is_some() || column.added.is_some() {
            values.push(default.unwrap_or(Value::Null));
            values.extend(column.added.clone());
        }
        entries.push(row::encode(&values)?);
    }
    if table.identity().is_some() {
        entries.push(encode_last_number(last)?);
    }
    for check in &table.checks {
        let mut name = Value::Text(check.name.clone());
        let mut rest = &check.condition.sql[..];
        while !rest.is_empty() {
            let (piece, others) = rest.split_at(rest.floor_char_boundary(MAX_PIECE));
            entries.push(row::encode(&[
                Value::Boolean(true),
                name,
                Value::Text(piece.into()),
            ])?);
            (name, rest) = (Value::Null, others);
        }
    }
    for key in &table.foreign_keys {
        let other = match key.table {
            TableId::Stored(number) => number,
            // Only to find out whether this fits.
            TableId::New(_) => 0,
        };
        entries.push(row::encode(&[
            Value::Boolean(false),
            Value::Text(key.name.clone()),
            Value::Integer(i64::from(key.number)),
            Value::Integer(i64::from(other)),
            Value::Integer(key.on_delete as i64),
            Value::Integer(key.on_update as i64),
        ])?);
        for (&column, &other) in key.columns.iter().zip(&key.others) {
            entries.push(row::encode(&[
                Value::Boolean(false),
                Value::Integer(column as i64),
                Value::Integer(other as i64),
            ])?);
        }
    }
    Ok(entries)
}

/// The rows of the catalog that define a view.
fn encode_view(view: &View) -> Result<Vec<Vec<u8>>> {
    let mut entries = vec![row::encode(&[
        Value::Null,
        Value::Text(view.name.clone()),
        Value::Integer(i64::from(view.number)),
    ])?];
    let mut rest = &view.sql[..];
    while !rest.is_empty() {
        let (piece, others) = rest.split_at(rest.floor_char_boundary(MAX_PIECE));
        entries.push(row::encode(&[Value::Null, Value::Text(piece.into())])?);
        rest = others;
    }
    for target in view.targets() {
        let Target::Table(listed) = target else {
            entries.push(row::encode(&[Value::Null, Value::Boolean(false)])?);
            continue;
        };
        let number = match listed.table {
            TableId::Stored(number) => number,
            // Only to find out whether this fits.
            TableId::New(_) => 0,
        };
        entries.push(row::encode(&[
            Value::Null,
            Value::Boolean(true),
            Value::Integer(i64::from(number)),
        ])?);
        for column in &listed.columns {
            entries.push(row::encode(&[
                Value::Null,
                Value::Integer(column.place as i64),
                Value::Text(column.name.clone()),
                Value::Boolean(column.is_used()),
            ])?);
        }
    }
    Ok(entries)
}

/// Adds what one of the rows after the first one says, without the `NULL`.
fn add_to_view(view: &mut StoredView, row: &[Value]) -> Result<()> {
    match row {
        [Value::Text(sql)] if view.targets.is_empty() => view.sql.push_str(sql),
        [Value::Boolean(false)] => view.targets.push(None),
        [Value::Boolean(true), Value::Integer(table)] => {
            let table = u32::try_from(*table).map_err(|_| damaged())?;
            let listed = Listed::of(TableId::Stored(table), Vec::new());
            view.targets.push(Some(listed));
        }
        [
            Value::Integer(place),
            Value::Text(name),
            Value::Boolean(used),
        ] => {
            let Some(Some(listed)) = view.targets.last_mut() else {
                return Err(damaged());
            };
            let place = usize::try_from(*place).map_err(|_| damaged())?;
            let mut last = listed.columns.last().into_iter();
            if last.any(|last| last.place >= place) {
                return Err(damaged());
            }
            let column = ListedColumn::new(place, name.clone(), *used);
            listed.columns.push(column);
        }
        _ => return Err(damaged()),
    }
    Ok(())
}

/// Makes a view from what the file says. It can only use views that come before it.
fn load_view(
    stored: StoredView,
    tables: &HashMap<String, Arc<Table>>,
    views: &HashMap<String, Arc<View>>,
) -> Result<View> {
    if stored.number == 0 || tables.contains_key(&stored.name) || views.contains_key(&stored.name) {
        return Err(damaged());
    }
    for listed in stored.targets.iter().flatten() {
        let table = tables.values().find(|table| table.id == listed.table);
        let count = table.ok_or_else(damaged)?.columns.len();
        if listed.columns.iter().any(|column| column.place >= count) {
            return Err(damaged());
        }
    }
    let targets = stored
        .targets
        .into_iter()
        .map(|target| target.map(Arc::new));
    let view = View::of(stored.name, stored.sql, targets.collect()).map_err(|_| damaged())?;
    let is_missing =
        |target: &Target| matches!(target, Target::View(name) if !views.contains_key(name));
    if view.targets().any(is_missing) {
        return Err(damaged());
    }
    Ok(View {
        number: stored.number,
        key: stored.key,
        ..view
    })
}

/// Removes the rows of a view in the catalog.
fn remove_view(pager: &mut Pager, view: &View) -> Result<()> {
    let end = view.key + encode_view(view)?.len() as u64;
    for key in view.key..end {
        btree::remove(pager, pager.catalog_root(), &key)?;
    }
    pager.schema_changed();
    Ok(())
}

/// How much of a long text goes into one row of the catalog. The name of a rule
/// has to fit there too.
const MAX_PIECE: usize = 500;

/// The first of the rows of the catalog that define an index. `table` is the
/// number of its table.
fn encode_index(table: u32, index: &Index, build: Build) -> Result<Vec<u8>> {
    let mut values = vec![
        index.name.clone().map_or(Value::Null, Value::Text),
        Value::Integer(i64::from(table)),
        Value::Integer(i64::from(index.root)),
        Value::Boolean(index.unique),
        build.encode(),
        Value::Boolean(index.primary),
    ];
    values.extend(encode_number(index.number, index.root));
    row::encode(&values)
}

/// Gives a table that has a number a root page, and adds it to the catalog in the
/// file.
fn add_table(pager: &mut Pager, table: &mut Table) -> Result<()> {
    table.root = btree::create::<u64>(pager)?;
    let entries = encode_table(table, 0)?;
    table.key = changes::append(pager, pager.catalog_root(), &entries)?;
    pager.schema_changed();
    Ok(())
}

/// Frees the pages of a table, and takes it out of the catalog in the file. Its
/// indexes have to be removed as well.
fn remove_table(pager: &mut Pager, table: &Table) -> Result<()> {
    btree::destroy::<u64>(pager, table.root)?;
    if table.values != 0 {
        btree::destroy::<Piece>(pager, table.values)?;
    }
    remove_definition(pager, table)?;
    pager.schema_changed();
    Ok(())
}

/// Removes the rows of a table in the catalog.
fn remove_definition(pager: &mut Pager, table: &Table) -> Result<()> {
    let end = table.key + encode_table(table, 0)?.len() as u64;
    for key in table.key..end {
        btree::remove(pager, pager.catalog_root(), &key)?;
    }
    Ok(())
}

/// Writes the definition of an altered table again, and the new names of its
/// indexes. `before` is what the table was for the transaction, and `newest` what
/// it is in the file. Returns the key of its first row.
fn replace_table(pager: &mut Pager, before: &Table, newest: &Table, now: &Table) -> Result<u64> {
    if !newest.is_same(before) {
        return Err(table_has_changed());
    }
    let mut new = now.columns.iter().skip(before.columns.len());
    if new.any(|column| column.added.is_none())
        && btree::last_key::<u64>(pager, newest.root)?.is_some()
    {
        return Err(Error::Conflict(
            "another transaction has added a row to a table that gets a column".into(),
        ));
    }
    for index in &newest.indexes {
        // Only what the transaction has renamed itself, because others can have
        // renamed the rest.
        let name_in = |table: &Table| {
            let mut indexes = table.indexes.iter();
            let found = indexes.find(|other| other.number == index.number && !other.dropped);
            found.and_then(|index| index.name.clone())
        };
        if let Some(name) = name_in(now)
            && name_in(before).is_some_and(|old| old != name)
        {
            let renamed = Index {
                name: Some(name),
                ..index.clone()
            };
            let entry = encode_index(newest.number, &renamed, index.build)?;
            btree::replace(pager, pager.catalog_root(), &index.key, &entry)?;
        }
    }
    let now = Table {
        number: newest.number,
        root: newest.root,
        values: newest.values,
        ..now.clone()
    };
    let last = match newest.identity() {
        Some(_) => read_last_number(pager, newest)?,
        None => 0,
    };
    let entries = encode_table(&now, last)?;
    remove_definition(pager, newest)?;
    let key = changes::append(pager, pager.catalog_root(), &entries)?;
    pager.schema_changed();
    Ok(key)
}

/// Gives an index a number and a root page, and adds it to the catalog in the
/// file. `table` is the number of its table.
fn add_index(pager: &mut Pager, table: u32, index: &mut Index) -> Result<()> {
    index.number = new_number(pager)?;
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

/// Gives the entries of `new`, which has been built, to the index with this number,
/// if it is still there. Either way, `new` is gone then.
pub fn replace_index(pager: &mut Pager, table: &Table, number: u32, new: &Index) -> Result<()> {
    let root = match table.indexes.iter().find(|index| index.number == number) {
        Some(old) => {
            let now = Index {
                root: new.root,
                ..old.clone()
            };
            let entry = encode_index(table.number, &now, now.build)?;
            btree::replace(pager, pager.catalog_root(), &old.key, &entry)?;
            old.root
        }
        None => new.root,
    };
    remove_index(
        pager,
        &Index {
            root,
            ..new.clone()
        },
    )
}

/// Entries from before version 7 can become longer in a copy, which adds their numbers.
fn check_copied(name: &str, entry: Vec<u8>) -> Result<Vec<u8>> {
    let too_long = || {
        Error::Limit(format!(
            "the name '{name}' is too long for a compact database; rename it first"
        ))
    };
    btree::check_size(&entry).map_err(|_| too_long())?;
    Ok(entry)
}

/// Copies all trees to the compact copy that the pager makes, and returns the root page of
/// the catalog there. `catalog` is as of the pager's snapshot.
pub fn copy(pager: &mut Pager, catalog: &Catalog) -> Result<PageNo> {
    // The rows of the catalog that are different in the copy, by their keys.
    let mut changed = BTreeMap::new();
    for table in catalog.tables() {
        let copy = Table {
            root: bulk::copy::<u64>(pager, table.root)?,
            values: match table.values {
                0 => 0,
                root => bulk::copy::<Piece>(pager, root)?,
            },
            ..table.clone()
        };
        changed.insert(table.key, check_copied(&table.name, encode_name(&copy)?)?);
        for index in &table.indexes {
            let root = bulk::copy::<Vec<u8>>(pager, index.root)?;
            let copy = Index {
                root,
                ..index.clone()
            };
            let entry = encode_index(table.number, &copy, index.build)?;
            let name = index.name.as_ref().unwrap_or(&table.name);
            changed.insert(index.key, check_copied(name, entry)?);
        }
    }
    let root = pager.catalog_root();
    if btree::get(pager, root, &LAST_NUMBER)?.is_none() {
        // What is there has its old root page as its number, which the number of pages
        // doesn't tell any more.
        let last = Value::Integer(i64::from(pager.page_count()));
        changed.insert(LAST_NUMBER, row::encode(&[last])?);
    }
    let mut builder = Builder::new(pager)?;
    let mut cursor = Cursor::<u64>::new(pager, root)?;
    while let Some((key, entry)) = cursor.next(pager)? {
        let entry = entry.to_vec();
        if key != LAST_NUMBER
            && let Some(number) = changed.remove(&LAST_NUMBER)
        {
            builder.add(pager, LAST_NUMBER, &number)?;
        }
        builder.add(pager, key, changed.get(&key).unwrap_or(&entry))?;
    }
    builder.finish(pager)
}

/// Saves where the large values of a table are.
pub fn set_values(pager: &mut Pager, table: &Table, values: PageNo) -> Result<()> {
    let entry = encode_name(&Table {
        values,
        ..table.clone()
    })?;
    btree::replace(pager, pager.catalog_root(), &table.key, &entry)?;
    pager.schema_changed();
    Ok(())
}

/// Saves how far an index has been built.
pub fn set_build(pager: &mut Pager, table: &Table, index: &Index, build: Build) -> Result<()> {
    let entry = encode_index(table.number, index, build)?;
    btree::replace(pager, pager.catalog_root(), &index.key, &entry)?;
    pager.schema_changed();
    Ok(())
}

/// Takes all entries out of an index that is being built.
pub fn start_build_again(pager: &mut Pager, table: &Table, index: &Index) -> Result<()> {
    btree::destroy::<Vec<u8>>(pager, index.root)?;
    let empty = Index {
        root: btree::create::<Vec<u8>>(pager)?,
        ..index.clone()
    };
    set_build(pager, table, &empty, Build::To(0))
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

/// The default of a column, whether it gets numbers, and what it has in rows from
/// before it was added.
type Defaults = (Option<ColumnDefault>, Option<Identity>, Option<Value>);

fn decode_default(values: &[Value]) -> Result<Defaults> {
    let (default, added) = match values {
        [] => return Ok((None, None, None)),
        [default] => (default, None),
        [default, added] => (default, Some(added.clone())),
        _ => return Err(damaged()),
    };
    let default = match default {
        Value::Boolean(true) => return Ok((None, Some(Identity::Always), added)),
        Value::Boolean(false) => return Ok((None, Some(Identity::ByDefault), added)),
        Value::Null => None,
        Value::Text(sql) => Some(ColumnDefault {
            expr: parse_default(sql).map_err(|_| damaged())?,
            sql: sql.clone(),
        }),
        _ => return Err(damaged()),
    };
    Ok((default, None, added))
}

fn decode_action(place: i64) -> Result<Action> {
    let action = usize::try_from(place)
        .ok()
        .and_then(|place| Action::ALL.get(place));
    action.map(|(action, _)| *action).ok_or_else(damaged)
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
    /// their numbers.
    fn disk_with_tables() -> (SimDisk, [u32; 2]) {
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
        let numbers = ["a", "b"].map(|name| catalog.tables[name].number);
        (disk, numbers)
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
    fn encode(table: u32, index: &Index) -> Vec<Vec<u8>> {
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

    fn definitions(db: &mut Database) -> Vec<(String, u32, PageNo)> {
        db.begin().unwrap();
        let tables = db.catalog.tables().flat_map(|table| {
            let indexes = table.indexes.iter();
            let indexes = indexes.map(|i| (i.name.clone().unwrap_or_default(), i.number, i.root));
            indexes.chain([(table.name.clone(), table.number, table.root)])
        });
        let mut tables: Vec<_> = tables.collect();
        tables.sort();
        db.pager.end();
        tables
    }

    /// A default can use the time, and so fail later although it worked at first.
    /// That only matters where it is used.
    #[test]
    fn a_default_that_fails() {
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER, b INTEGER DEFAULT 1)")
            .unwrap();
        let table = Arc::make_mut(db.catalog.tables.get_mut("t").unwrap());
        table.columns[1].default.as_mut().unwrap().expr = parse_default("(1 / 0)").unwrap();
        for (sql, works) in [
            ("INSERT INTO t VALUES (1, 2)", true),
            ("INSERT INTO t (b, a) SELECT 1, 2", true),
            ("UPDATE t SET a = DEFAULT, b = 2", true),
            ("INSERT INTO t (a) VALUES (1)", false),
            ("INSERT INTO t (a) SELECT 1", false),
            ("INSERT INTO t VALUES (1, 2), (1, DEFAULT)", false),
            ("UPDATE t SET b = DEFAULT", false),
        ] {
            assert_eq!(db.execute(sql).is_ok(), works, "{sql}");
        }
    }

    #[test]
    fn numbers_are_never_used_again() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        let (mut numbers, mut roots) = (HashSet::new(), HashSet::new());
        for round in 0..20 {
            for name in ["t", "u"] {
                let sql = format!("CREATE TABLE {name} (a INTEGER PRIMARY KEY, b TEXT)");
                db.execute(&sql).unwrap();
            }
            db.execute("CREATE INDEX i ON u (b)").unwrap();
            let found = definitions(&mut db);
            assert_eq!(found.len(), 5);
            for (name, number, root) in found {
                assert!(numbers.insert(number), "{name}");
                roots.insert(root);
            }
            db.execute("DROP TABLE t").unwrap();
            db.execute("DROP TABLE u").unwrap();
            if round % 3 == 0 {
                db.close().unwrap();
                db = Database::open_on(Box::new(disk.clone())).unwrap();
            }
        }
        // Their pages are.
        assert!(roots.len() < 10, "{roots:?}");
    }

    /// Before version 7, there were no numbers.
    #[test]
    fn older_definitions_get_numbers() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        let sql = "CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT)";
        db.execute(sql).unwrap();
        db.execute("CREATE INDEX i ON t (b)").unwrap();
        db.execute("INSERT INTO t VALUES (1, 'one')").unwrap();
        db.begin().unwrap();
        db.pager.start_writing().unwrap();
        let (catalog, pager) = (&db.catalog, &mut db.pager);
        let root = pager.catalog_root();
        btree::remove(pager, root, &LAST_NUMBER).unwrap();
        let table = catalog.table("t").unwrap();
        let old_table = Table {
            number: table.root,
            ..Table::clone(table)
        };
        let entry = encode_name(&old_table).unwrap();
        btree::replace(pager, root, &table.key, &entry).unwrap();
        for index in &table.indexes {
            let old = Index {
                number: index.root,
                ..index.clone()
            };
            let entry = encode_index(table.root, &old, Build::Finished).unwrap();
            btree::replace(pager, root, &index.key, &entry).unwrap();
        }
        pager.schema_changed();
        pager.commit().unwrap();

        let old = definitions(&mut db);
        assert_eq!(old.len(), 3);
        assert!(
            old.iter().all(|(_, number, root)| number == root),
            "{old:?}"
        );
        db.execute("INSERT INTO t VALUES (2, 'two')").unwrap();
        db.execute("DROP TABLE t").unwrap();
        db.execute(sql).unwrap();
        db.execute("CREATE INDEX i ON t (b)").unwrap();
        let new = definitions(&mut db);
        assert_eq!(new.len(), 3);
        for (_, number, _) in new {
            assert!(old.iter().all(|old| number != old.1 && number != old.2));
        }
        crate::changes::tests::check_indexes(&mut db);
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

    #[test]
    fn damaged_foreign_keys_are_noticed() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE p (a INTEGER, b INTEGER, UNIQUE (b, a))")
            .unwrap();
        let p = db.catalog.table("p").unwrap().number;
        let column = db.catalog.table("p").unwrap().columns[0].clone();
        let table = |keys: Vec<ForeignKey>| {
            let table = Table {
                name: "c".into(),
                number: 90,
                root: 91,
                foreign_keys: keys,
                ..Table::sample(vec![column.clone()], Vec::new())
            };
            encode_table(&table, 0).unwrap()
        };
        let key = |table: u32, columns: &[usize], others: &[usize]| ForeignKey {
            name: "k".into(),
            number: 92,
            columns: columns.to_vec(),
            table: TableId::Stored(table),
            others: others.to_vec(),
            on_delete: Action::None,
            on_update: Action::SetDefault,
        };
        let fine = || table(vec![key(p, &[0, 0], &[0, 1])]);
        let mut without_name = fine();
        without_name.remove(2);
        let other = row::encode(&[Value::Text("x".into()), Value::Integer(95)]).unwrap();
        let mut in_other = fine();
        in_other.insert(3, other);
        let cases = [
            ("no such table", table(vec![key(80, &[0], &[0])])),
            ("no columns", table(vec![key(p, &[], &[])])),
            ("no such column", table(vec![key(p, &[0, 1], &[0, 1])])),
            ("no unique index", table(vec![key(p, &[0], &[0])])),
            ("only columns", without_name),
            ("columns of another table", in_other),
        ];
        db.close().unwrap();
        let good = disk.fork();
        append(&good, &fine());
        let db = Database::open_on(Box::new(good)).unwrap();
        assert_eq!(db.catalog.references_to(TableId::Stored(p)).count(), 1);
        for (case, entries) in cases {
            let disk = disk.fork();
            append(&disk, &entries);
            let result = Database::open_on(Box::new(disk));
            assert!(matches!(result, Err(Error::Corrupt(_))), "{case}");
        }
    }

    #[test]
    fn damaged_views_are_noticed() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER, b INTEGER)").unwrap();
        let t = i64::from(db.catalog.table("t").unwrap().number);
        db.close().unwrap();
        let (null, text) = (|| Value::Null, |text: &str| Value::Text(text.into()));
        let name = |name: &str, number| vec![null(), text(name), Value::Integer(number)];
        let sql = |sql: &str| vec![null(), text(sql)];
        let table = |table| vec![null(), Value::Boolean(true), Value::Integer(table)];
        let column = |place, name: &str| {
            vec![
                null(),
                Value::Integer(place),
                text(name),
                Value::Boolean(true),
            ]
        };
        let view = || vec![null(), Value::Boolean(false)];
        let (first, query) = (name("v", 90), sql("SELECT * FROM t"));
        let fine = [&first, &query, &table(t), &column(0, "a"), &column(1, "b")];
        let fine = fine.map(|row| row.clone()).to_vec();
        let with = |place: usize, row: Vec<Value>| {
            let mut rows = fine.clone();
            rows[place] = row;
            rows
        };
        let and = |rows: &[Vec<Value>]| [&fine[..], rows].concat();
        let second =
            |from: &str| and(&[name("w", 91), sql(&format!("SELECT 1 FROM {from}")), view()]);
        for rows in [fine.clone(), second("v")] {
            let good = disk.fork();
            let rows = rows.iter().map(|row| row::encode(row).unwrap());
            append(&good, &rows.collect::<Vec<_>>());
            let mut db = Database::open_on(Box::new(good)).unwrap();
            db.execute("SELECT * FROM v").unwrap();
        }
        let cases = [
            ("no such table", with(2, table(80))),
            ("another name of a table", with(0, name("t", 90))),
            ("number of a table", with(0, name("v", t))),
            ("no number", with(0, name("v", 0))),
            ("no query", with(1, sql("SELECT"))),
            ("more tables", with(1, sql("SELECT * FROM t, t AS u"))),
            ("no tables", with(1, sql("SELECT 1"))),
            ("no such column", with(4, column(2, "c"))),
            ("a column twice", with(4, column(0, "c"))),
            ("no first row", fine[1..].to_vec()),
            ("no such view", second("w")),
            ("twice", and(&fine)),
            ("late SQL", and(&[sql(", u")])),
            (
                "column of a view",
                and(&[
                    name("w", 91),
                    sql("SELECT 1 FROM v"),
                    view(),
                    column(0, "a"),
                ]),
            ),
        ];
        for (case, rows) in cases {
            let disk = disk.fork();
            let rows = rows.iter().map(|row| row::encode(row).unwrap());
            append(&disk, &rows.collect::<Vec<_>>());
            let result = Database::open_on(Box::new(disk));
            assert!(matches!(result, Err(Error::Corrupt(_))), "{case}");
        }
    }
}

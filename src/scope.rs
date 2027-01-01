//! Finds the columns that the names in a statement stand for.

use std::collections::HashSet;
use std::sync::Arc;

use crate::catalog::Table;
use crate::error::{Error, Result};
use crate::expr::ExprType;
use crate::sql::ast::Name;
use crate::views::Listed;

/// The names and types of a table's columns. Those that have been dropped have an
/// empty name, which nothing else has.
pub fn columns_of(table: &Table) -> Vec<(String, ExprType)> {
    let columns = table.columns.iter();
    columns
        .map(|column| (column.name.clone(), Some(column.data_type)))
        .collect()
}

/// The columns of the rows that a query reads. With several tables, a row has
/// those of the first one, then those of the second, and so on.
#[derive(Default)]
pub struct Scope {
    columns: Vec<Column>,
    /// The names of the tables, in their order.
    tables: Vec<String>,
    /// The places of the columns that `*` stands for, and that can be used
    /// without the name of a table. Of two columns that `USING` joins, only one
    /// is there.
    shown: Vec<usize>,
    /// The tables that a view reads, each with the place of its first column.
    listed: Vec<(usize, Arc<Listed>)>,
}

struct Column {
    /// Can have capital letters, if it is what the query calculates.
    name: String,
    data_type: ExprType,
    /// The place of its table.
    table: usize,
}

impl Scope {
    /// Only the columns of one table.
    pub fn of_table(table: &Table) -> Scope {
        let mut scope = Scope::default();
        scope.add_columns(columns_of(table), &table.name);
        scope
    }

    /// How many columns a row has.
    pub fn width(&self) -> usize {
        self.columns.len()
    }

    /// Adds the columns of a table to the right, which statements know by this
    /// name.
    pub fn add(&mut self, columns: Vec<(String, ExprType)>, name: &str) -> Result<()> {
        if self.tables.iter().any(|other| other == name) {
            return Err(Error::Semantic(format!(
                "there are two tables called '{name}' in the query, so one needs another name"
            )));
        }
        self.add_columns(columns, name);
        Ok(())
    }

    /// Lets the last table, which a view reads, know which of its columns are used.
    pub fn watch(&mut self, listed: Arc<Listed>) {
        let last = self.tables.len() - 1;
        let first = self.columns.iter().position(|column| column.table == last);
        self.listed.extend(first.map(|first| (first, listed)));
    }

    fn set_used(&self, place: usize) {
        let count = self.listed.partition_point(|(first, _)| *first <= place);
        if let Some((first, listed)) = self.listed[..count].last()
            && self.columns[*first].table == self.columns[place].table
        {
            listed.set_used(place - first);
        }
    }

    fn add_columns(&mut self, columns: Vec<(String, ExprType)>, name: &str) {
        let start = self.width();
        let number = self.tables.len();
        self.tables.push(name.into());
        let columns = columns.into_iter().map(|(name, data_type)| Column {
            name,
            data_type,
            table: number,
        });
        self.columns.extend(columns);
        let places = start..self.width();
        self.shown
            .extend(places.filter(|&place| !self.columns[place].name.is_empty()));
    }

    /// Joins the last table to the ones before with `USING`: these columns are
    /// there only once, and come first. Returns the two places of each.
    pub fn join_using(&mut self, names: &[String]) -> Result<Vec<(usize, usize)>> {
        let last = self.tables.len() - 1;
        let mut pairs = Vec::with_capacity(names.len());
        for name in names {
            let (right, left): (Vec<_>, Vec<_>) = self
                .shown
                .iter()
                .filter(|&&place| self.columns[place].name.eq_ignore_ascii_case(name))
                .partition(|&&place| self.columns[place].table == last);
            match (&left[..], &right[..]) {
                ([left], [right]) => pairs.push((*left, *right)),
                ([_, _, ..], _) => return Err(self.ambiguous(name, &left)),
                ([], _) => {
                    return Err(Error::Semantic(format!(
                        "no table before '{}' has a column '{name}' for USING",
                        self.tables[last]
                    )));
                }
                (_, _) => {
                    return Err(Error::Semantic(format!(
                        "table '{}' has no column '{name}' for USING",
                        self.tables[last]
                    )));
                }
            }
        }
        let joined: HashSet<usize> = pairs.iter().flat_map(|&(a, b)| [a, b]).collect();
        if joined.len() < 2 * pairs.len() {
            return Err(Error::Semantic("a column is listed twice in USING".into()));
        }
        joined.iter().for_each(|&place| self.set_used(place));
        self.shown.retain(|place| !joined.contains(place));
        self.shown.splice(0..0, pairs.iter().map(|pair| pair.0));
        Ok(pairs)
    }

    /// The places of the columns that a name could stand for.
    fn find(&self, name: &Name) -> Vec<usize> {
        let has_name = |place: &usize| {
            let other = &self.columns[*place].name;
            other.eq_ignore_ascii_case(&name.column)
        };
        match &name.table {
            None => self.shown.iter().copied().filter(has_name).collect(),
            Some(table) => {
                let is_in = |place: &usize| self.tables[self.columns[*place].table] == *table;
                let places = 0..self.width();
                places.filter(has_name).filter(is_in).collect()
            }
        }
    }

    /// Whether a name can only be meant for the tables here, even if it is wrong.
    pub fn knows(&self, name: &Name) -> bool {
        match &name.table {
            Some(table) => self.tables.contains(table),
            None => self.has_column(&name.column),
        }
    }

    /// Whether a name by itself stands for a column, or for any of several.
    pub fn has_column(&self, name: &str) -> bool {
        let mut places = self.shown.iter();
        places.any(|&place| self.columns[place].name.eq_ignore_ascii_case(name))
    }

    /// The place and type of a column.
    pub fn resolve(&self, name: &Name) -> Result<(usize, ExprType)> {
        if let Some(table) = &name.table {
            self.check_table(table)?;
        }
        let places = self.find(name);
        match places[..] {
            [place] => {
                self.set_used(place);
                Ok((place, self.columns[place].data_type))
            }
            [] => Err(Error::Semantic(match (&name.table, &self.tables[..]) {
                (None, []) => format!("there is no column '{name}' without a table"),
                (Some(table), _) => format!("table '{table}' has no column '{}'", name.column),
                // Queries that are combined have no name.
                (None, [table]) if table.is_empty() => {
                    format!("the result has no column '{name}'")
                }
                (None, [table]) => format!("table '{table}' has no column '{name}'"),
                (None, _) => format!("no table in the query has a column '{name}'"),
            })),
            _ => Err(self.ambiguous(&name.column, &places)),
        }
    }

    fn ambiguous(&self, column: &str, places: &[usize]) -> Error {
        let tables = places.iter().map(|&place| self.columns[place].table);
        let tables: Vec<_> = tables.map(|table| &self.tables[table][..]).collect();
        Error::Semantic(format!(
            "'{column}' could be a column of any of these tables: {}",
            tables.join(", ")
        ))
    }

    fn check_table(&self, name: &str) -> Result<usize> {
        let place = self.tables.iter().position(|table| table == name);
        place
            .ok_or_else(|| Error::Semantic(format!("there is no table '{name}' in this statement")))
    }

    pub fn data_type(&self, place: usize) -> ExprType {
        self.columns[place].data_type
    }

    /// The places and names of the columns that `*` stands for, or `t.*`.
    pub fn all(&self, table: Option<&str>) -> Result<Vec<(usize, &str)>> {
        let places: Vec<usize> = match table {
            None if self.tables.is_empty() => {
                return Err(Error::Semantic("'*' needs a table to read from".into()));
            }
            None => self.shown.clone(),
            Some(table) => {
                let table = self.check_table(table)?;
                let places = 0..self.width();
                places
                    .filter(|&place| self.columns[place].table == table)
                    .filter(|&place| !self.columns[place].name.is_empty())
                    .collect()
            }
        };
        places.iter().for_each(|&place| self.set_used(place));
        let columns = places.into_iter();
        Ok(columns
            .map(|place| (place, &self.columns[place].name[..]))
            .collect())
    }

    /// What to call a column in an error message.
    pub fn name(&self, place: usize) -> String {
        let column = &self.columns[place];
        match &self.tables[..] {
            [_] => column.name.clone(),
            tables => format!("{}.{}", tables[column.table], column.name),
        }
    }
}

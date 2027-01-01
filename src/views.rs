//! Views, which are queries that have a name and can be used like tables.
//!
//! A view keeps its SQL as it was created. So that it goes on meaning the same, it also
//! knows each table that it reads by its number, and which columns that had then, with
//! their names. Renaming any of them makes no difference to the view, and neither do
//! new columns. Only for people, the SQL is adapted to what the tables are like now.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::catalog::{Catalog, Table};
use crate::changes::{Changes, TableId};
use crate::error::{Error, Result};
use crate::expr::ExprType;
use crate::prepared;
use crate::query::{self, Source};
use crate::sql::ast::{From, Select};
use crate::sql::{Mention, Size, Written, WrittenView, parse_view, quoted, replace_token};
use crate::storage::pager::Pager;

/// A table as a view sees it.
#[derive(Debug)]
pub struct Listed {
    pub table: TableId,
    /// The columns that it had when the view was created.
    pub columns: Vec<ListedColumn>,
    all_read: AtomicBool,
}

#[derive(Debug)]
pub struct ListedColumn {
    pub place: usize,
    /// Its name when the view was created.
    pub name: String,
    /// What the view calls it.
    alias: String,
    used: AtomicBool,
}

impl ListedColumn {
    pub fn new(place: usize, name: String, used: bool) -> ListedColumn {
        ListedColumn {
            place,
            alias: name.clone(),
            name,
            used: used.into(),
        }
    }

    /// Whether the view needs it.
    pub fn is_used(&self) -> bool {
        self.used.load(Ordering::Relaxed)
    }
}

impl PartialEq for Listed {
    fn eq(&self, other: &Listed) -> bool {
        let columns = |listed: &Listed| -> Vec<_> {
            let columns = listed.columns.iter();
            columns.map(|c| (c.place, c.alias.clone())).collect()
        };
        self.table == other.table && columns(self) == columns(other)
    }
}

impl Listed {
    pub fn of(table: TableId, columns: Vec<ListedColumn>) -> Listed {
        Listed {
            table,
            columns,
            all_read: false.into(),
        }
    }

    /// A table as it is now.
    fn new(table: &Table) -> Listed {
        let columns = table.columns.iter().enumerate();
        let columns = columns.filter(|(_, column)| !column.is_dropped());
        let columns =
            columns.map(|(place, column)| ListedColumn::new(place, column.name.clone(), false));
        Listed::of(table.id, columns.collect())
    }

    fn copy(&self, table: TableId) -> Listed {
        let columns = self.columns.iter();
        let columns = columns.map(|c| ListedColumn::new(c.place, c.name.clone(), c.is_used()));
        Listed::of(table, columns.collect())
    }

    /// Gives the first columns other names.
    fn rename(mut self, names: &[String], table: &str) -> Result<Listed> {
        if names.len() > self.columns.len() {
            return Err(too_many_names(names.len(), table, self.columns.len()));
        }
        for (column, name) in self.columns.iter_mut().zip(names) {
            column.alias.clone_from(name);
        }
        Ok(self)
    }

    /// The names and types of all columns that the table has now. Those that the view
    /// doesn't know have no name.
    pub fn columns_of(&self, table: &Table) -> Vec<(String, ExprType)> {
        let columns = table.columns.iter();
        let columns = columns.map(|column| (String::new(), Some(column.data_type)));
        let mut columns: Vec<_> = columns.collect();
        for column in &self.columns {
            if !table.columns[column.place].is_dropped() {
                columns[column.place].0.clone_from(&column.alias);
            }
        }
        columns
    }

    /// Notes that the view needs the column at this place.
    pub fn set_used(&self, place: usize) {
        if let Ok(found) = self.columns.binary_search_by_key(&place, |c| c.place) {
            self.columns[found].used.store(true, Ordering::Relaxed);
        }
    }

    pub fn uses(&self, place: usize) -> bool {
        let mut columns = self.columns.iter();
        columns.any(|column| column.place == place && column.is_used())
    }

    /// Notes that a `*` in the view stands for its columns.
    pub fn set_all_read(&self) {
        self.all_read.store(true, Ordering::Relaxed);
    }

    /// What has to be in the place of this in the SQL of a view so that it still means
    /// the same, or `None` if it does already.
    fn sql(&self, sql: &str, written: &Written, table: &Table) -> Option<String> {
        let now = |place: usize| &table.columns[place].name;
        let columns = self.columns.iter();
        let known: Vec<_> = columns.filter(|c| !now(c.place).is_empty()).collect();
        let others = Listed::new(table).columns.into_iter().map(|c| c.name);
        // Those that were added come last.
        let others: Vec<_> = others.skip(known.len()).collect();
        let name = quoted(&table.name);
        if self.all_read.load(Ordering::Relaxed) && !others.is_empty() {
            let columns = known.iter().map(|column| {
                let (now, alias) = (now(column.place), quoted(&column.alias));
                match *now == column.alias {
                    true => alias.into_owned(),
                    false => format!("{} AS {alias}", quoted(now)),
                }
            });
            let columns: Vec<_> = columns.collect();
            return Some(format!(
                "(SELECT {} FROM {name}) AS {}",
                columns.join(", "),
                quoted(&written.alias)
            ));
        }
        // Without other names, the view could mean one of these where it didn't before.
        let has_others = others.iter().any(|other| has_name(sql, other));
        // If one is gone, the names in the SQL belong to other columns now.
        let is_shifted = known.len() < self.columns.len()
            && self
                .columns
                .iter()
                .any(|column| column.alias != column.name);
        if table.name == written.name
            && !has_others
            && !is_shifted
            && known.iter().all(|column| column.name == *now(column.place))
        {
            return None;
        }
        let mut new = name.into_owned();
        let aliases = known.iter().map(|column| column.alias.clone());
        let mut aliases: Vec<String> = aliases.collect();
        if has_others {
            for other in others {
                // Others could always be there, with their quotes.
                let other = if is_plain(&other) { &other } else { "column" };
                let mut names = (1..).map(|number| format!("{other}_{number}"));
                let free = names.find(|new| !has_name(sql, new) && !aliases.contains(new));
                aliases.extend(free);
            }
        }
        let has_aliases =
            has_others || { known.iter() }.any(|column| column.alias != *now(column.place));
        if has_aliases || written.alias != table.name {
            new += &format!(" AS {}", quoted(&written.alias));
        }
        if has_aliases {
            let aliases: Vec<_> = aliases.iter().map(|alias| quoted(alias)).collect();
            new += &format!(" ({})", aliases.join(", "));
        }
        Some(new)
    }
}

fn is_word(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

fn is_plain(name: &str) -> bool {
    name.chars().all(is_word)
}

/// Whether a name could be anywhere in this SQL.
fn has_name(sql: &str, name: &str) -> bool {
    match is_plain(name) {
        true => { sql.split(|c| !is_word(c)) }.any(|word| word.eq_ignore_ascii_case(name)),
        // It can have quotes that are written twice.
        false => true,
    }
}

pub fn too_many_names(names: usize, table: &str, columns: usize) -> Error {
    Error::Semantic(format!(
        "there are {names} names for the columns of '{table}', which has only {columns}"
    ))
}

/// Something in the `FROM` of a view.
#[derive(Debug)]
pub enum Target {
    Table(Arc<Listed>),
    /// Another view, which can't be renamed or dropped as long as this one is there.
    View(String),
}

#[derive(Debug)]
pub struct View {
    pub name: String,
    /// Tells it from another that had the same name, and is 0 until it is committed.
    pub number: u32,
    /// The key of its first row in the catalog. Until it has one, this only says which
    /// of the new ones came first.
    pub key: u64,
    /// The query as it was when the view was created.
    pub sql: String,
    /// In this, the tables are replaced by what the view knows of them.
    pub select: Select,
    pub size: Size,
    /// The tables and views that it reads, in the order of the SQL.
    pub references: Vec<(Written, Target)>,
    /// Where the SQL has names from `WITH`.
    pub mentions: Vec<Mention>,
    /// The expressions in it that are also the names of their columns.
    pub unnamed: Vec<Range<usize>>,
}

impl View {
    /// A view of what there is now.
    fn new(catalog: &Catalog, name: String, sql: String) -> Result<View> {
        View::parse(name, sql, &mut |table| {
            Ok(match catalog.view(table) {
                Some(_) => Target::View(table.into()),
                None => Target::Table(Listed::new(catalog.table(table)?).into()),
            })
        })
    }

    /// A view that reads these, in the order of its SQL.
    /// `None` stands for another view.
    pub fn of(name: String, sql: String, targets: Vec<Option<Arc<Listed>>>) -> Result<View> {
        let mut targets = targets.into_iter();
        let view = View::parse(name, sql, &mut |table| match targets.next() {
            Some(Some(listed)) => Ok(Target::Table(listed)),
            Some(None) => Ok(Target::View(table.into())),
            None => Err(damaged()),
        })?;
        match targets.next() {
            None => Ok(view),
            Some(_) => Err(damaged()),
        }
    }

    /// The same view for other numbers of tables.
    pub fn with_tables(&self, number: &dyn Fn(TableId) -> TableId) -> Result<View> {
        let targets = self.targets().map(|target| match target {
            Target::Table(listed) => Some(Arc::new(listed.copy(number(listed.table)))),
            Target::View(_) => None,
        });
        let view = View::of(self.name.clone(), self.sql.clone(), targets.collect())?;
        Ok(View {
            number: self.number,
            key: self.key,
            ..view
        })
    }

    fn parse(
        name: String,
        sql: String,
        find: &mut dyn FnMut(&str) -> Result<Target>,
    ) -> Result<View> {
        let mut targets = Vec::new();
        let written = parse_view(&sql, &mut |table, names| {
            let (target, from) = match find(table)? {
                Target::Table(listed) => {
                    let listed = listed.copy(listed.table).rename(names, table)?;
                    let listed = Arc::new(listed);
                    (Target::Table(listed.clone()), From::Listed(listed))
                }
                view => (view, From::Table(table.into())),
            };
            targets.push(target);
            Ok(from)
        })?;
        let WrittenView {
            select,
            tables,
            mentions,
            unnamed,
        } = written;
        Ok(View {
            name,
            number: 0,
            key: 0,
            size: Size::of(&select),
            sql,
            select,
            references: tables.into_iter().zip(targets).collect(),
            mentions,
            unnamed,
        })
    }

    pub fn targets(&self) -> impl Iterator<Item = &Target> {
        self.references.iter().map(|(_, target)| target)
    }

    /// The tables that it reads, each as often as it is in the SQL.
    pub fn tables(&self) -> impl Iterator<Item = &Listed> {
        self.targets().filter_map(|target| match target {
            Target::Table(listed) => Some(&**listed),
            Target::View(_) => None,
        })
    }

    pub fn reads_table(&self, table: TableId) -> bool {
        self.tables().any(|listed| listed.table == table)
    }

    pub fn reads_view(&self, name: &str) -> bool {
        let mut targets = self.targets();
        targets.any(|target| matches!(target, Target::View(other) if other == name))
    }

    /// Another name for a query of `WITH`, which nothing has.
    fn free_name(&self, catalog: &Catalog, name: &str) -> String {
        let is_free = |new: &String| {
            !catalog.has_table(new)
                && catalog.view(new).is_none()
                && self.mentions.iter().all(|mention| mention.name != *new)
                && self
                    .references
                    .iter()
                    .all(|(written, _)| written.name != *new)
        };
        let mut names = (1..).map(|number| format!("{name}_{number}"));
        names
            .find(is_free)
            .expect("there are more numbers than names")
    }

    /// The statement that creates this view with the tables as they are now.
    pub fn sql(&self, catalog: &Catalog) -> String {
        let mut changes: Vec<(Range<usize>, String)> = Vec::new();
        let mut new_names = HashSet::new();
        for (written, target) in &self.references {
            if let Target::Table(listed) = target
                && let Some(table) = catalog.table_with_id(listed.table)
                && let Some(new) = listed.sql(&self.sql, written, table)
            {
                changes.push((written.at.clone(), new));
                if table.name != written.name {
                    new_names.insert(&table.name);
                }
            }
        }
        // `WITH` would take these names away from the tables.
        for mention in &self.mentions {
            if new_names.contains(&mention.name) {
                let new = self.free_name(catalog, &mention.name);
                let mut new = quoted(&new).into_owned();
                if mention.is_read {
                    new += &format!(" AS {}", quoted(&mention.name));
                }
                changes.push((mention.at.clone(), new));
            }
        }
        // These columns keep their names, which would change with the SQL.
        let changed = self.unnamed.iter().filter(|expr| {
            let mut changes = changes.iter();
            changes.any(|(at, _)| expr.contains(&at.start))
        });
        let named = changed.map(|expr| {
            let name = quoted(&self.sql[expr.clone()]).into_owned();
            (expr.end..expr.end, format!(" AS {name}"))
        });
        let named: Vec<_> = named.collect();
        changes.extend(named);
        changes.sort_unstable_by_key(|(at, _)| std::cmp::Reverse(at.start));
        let mut sql = self.sql.clone();
        for (at, new) in changes {
            match at.is_empty() {
                true => sql.insert_str(at.start, &new),
                false => replace_token(&mut sql, at, &new),
            }
        }
        format!("CREATE VIEW {} AS {sql}", quoted(&self.name))
    }
}

fn damaged() -> Error {
    Error::corrupt("the definition of a view is damaged")
}

/// Creates a view, after checking that its query can run.
pub fn create(
    pager: &mut Pager,
    catalog: &mut Catalog,
    changes: &Changes,
    name: String,
    sql: String,
) -> Result<()> {
    let view = View::new(catalog, name, sql)?;
    let select = prepared::query_of_view(&view, catalog)?;
    let source = &mut Source {
        pager,
        changes,
        catalog,
        is_sample: true,
    };
    // This also finds out which columns it uses.
    let columns = query::plan(source, select)?.columns;
    for (place, column) in columns.iter().enumerate() {
        let mut others = columns[..place].iter();
        if others.any(|other| other.eq_ignore_ascii_case(column)) {
            return Err(Error::Semantic(format!(
                "the view would have two columns called '{column}', so one needs another name"
            )));
        }
    }
    catalog.create_view(pager, view)
}

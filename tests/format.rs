//! A reader of database files that shares no code with the engine, and only relies on what
//! docs/format.md says. If this has to be changed, files have changed as well: they then
//! need another version of the format, and the document has to describe that.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use tradewinddb::{Database, Value};

const PAGE: usize = 4096;

fn crc32c(bytes: impl IntoIterator<Item = u8>) -> u32 {
    !bytes.into_iter().fold(!0, |crc: u32, byte| {
        (0..8).fold(crc ^ u32::from(byte), |crc, _| {
            crc >> 1 ^ if crc & 1 == 1 { 0x82F6_3B78 } else { 0 }
        })
    })
}

/// Takes numbers and bytes from the start.
struct Bytes<'b>(&'b [u8]);

impl<'b> Bytes<'b> {
    fn take(&mut self, count: usize) -> &'b [u8] {
        let (taken, rest) = self.0.split_at(count);
        self.0 = rest;
        taken
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        self.take(N).try_into().unwrap()
    }

    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }

    fn u16(&mut self) -> usize {
        u16::from_le_bytes(self.array()).into()
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.array())
    }

    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.array())
    }
}

/// What the file says about a value, which is close to what SQL shows.
#[derive(Debug, Clone, PartialEq)]
enum Field {
    Null,
    Integer(i64),
    Text(String),
    Boolean(bool),
    Real(f64),
    /// All digits, and how many are after the point.
    Decimal(i128, u8),
    Blob(Vec<u8>),
    Date(i32),
    Timestamp(i64),
}

impl Field {
    fn integer(&self) -> i64 {
        match self {
            Field::Integer(number) => *number,
            other => panic!("{other:?} should be a number"),
        }
    }

    fn text(&self) -> &str {
        match self {
            Field::Text(text) => text,
            other => panic!("{other:?} should be a text"),
        }
    }

    /// The same as the engine's value.
    fn value(&self) -> Value {
        match self {
            Field::Null => Value::Null,
            Field::Integer(number) => Value::Integer(*number),
            Field::Text(text) => Value::Text(text.clone()),
            Field::Boolean(is_true) => Value::Boolean(*is_true),
            Field::Real(number) => Value::Real(*number),
            Field::Blob(bytes) => Value::Blob(bytes.clone().into()),
            Field::Decimal(digits, scale) => {
                let (scale, sign) = (usize::from(*scale), if *digits < 0 { "-" } else { "" });
                let digits = format!("{:0>1$}", digits.unsigned_abs(), scale + 1);
                let (whole, rest) = digits.split_at(digits.len() - scale);
                let point = if scale > 0 { "." } else { "" };
                Value::Decimal(format!("{sign}{whole}{point}{rest}").parse().unwrap())
            }
            Field::Date(days) => {
                let epoch = tradewinddb::Date::new(1970, 1, 1).unwrap();
                assert_eq!(epoch.days(), 0);
                Value::Date(tradewinddb::Date::from_days(*days).unwrap())
            }
            Field::Timestamp(micros) => {
                Value::Timestamp(tradewinddb::Timestamp::from_micros(*micros).unwrap())
            }
        }
    }

    /// As it is in the key of an index.
    fn key(&self) -> Vec<u8> {
        let content = |tag: u8, bytes: &[u8]| {
            let mut key = vec![tag];
            for &byte in bytes {
                key.push(byte);
                key.extend((byte == 0).then_some(255));
            }
            key.extend([0, 0]);
            key
        };
        let number = |tag: u8, mut bytes: Vec<u8>| {
            bytes[0] ^= 128;
            bytes.insert(0, tag);
            bytes
        };
        match self {
            Field::Null => vec![0],
            Field::Integer(i) => number(1, i.to_be_bytes().into()),
            Field::Text(text) => content(2, text.as_bytes()),
            Field::Boolean(false) => vec![3],
            Field::Boolean(true) => vec![4],
            Field::Real(r) => {
                let mut bytes = r.to_be_bytes();
                if bytes[0] >= 128 {
                    bytes[0] ^= 127;
                    bytes[1..].iter_mut().for_each(|byte| *byte = !*byte);
                }
                number(5, bytes.into())
            }
            Field::Decimal(digits, _) => number(6, digits.to_be_bytes().into()),
            Field::Blob(bytes) => content(7, bytes),
            Field::Date(days) => number(8, days.to_be_bytes().into()),
            Field::Timestamp(micros) => number(9, micros.to_be_bytes().into()),
        }
    }
}

/// The sorts of trees, by the kind of their leaves.
const TABLE: usize = 1;
const INDEX: usize = 4;
const LARGE: usize = 6;

/// The key and the content of each entry of a tree. The bytes of the key are in an order
/// that can be compared.
type Entries = Vec<(Vec<u8>, Vec<u8>)>;

struct File {
    bytes: Vec<u8>,
    page_count: u32,
    catalog: u32,
    first_free: u32,
    /// The pages that have been read.
    seen: BTreeSet<u32>,
}

impl File {
    fn new(bytes: Vec<u8>) -> File {
        let mut header = Bytes(&bytes[..PAGE]);
        assert_eq!(header.take(8), b"TRADEWND");
        assert_eq!((header.u32(), header.u32()), (9, 4096));
        let (page_count, catalog) = (header.u32(), header.u32());
        let _id = header.u64();
        let checksum = header.u32();
        let first_free = header.u32();
        let without = [&[0; 4], &bytes[..32], &bytes[36..PAGE]].concat();
        assert_eq!(checksum, crc32c(without));
        assert!(bytes[44..PAGE].iter().all(|&byte| byte == 0));
        assert!(bytes.len() >= page_count as usize * PAGE);
        File {
            bytes,
            page_count,
            catalog,
            first_free,
            seen: BTreeSet::from([0]),
        }
    }

    /// Reads a page without its checksum. No page is used twice.
    fn page(&mut self, no: u32) -> Vec<u8> {
        assert!(no < self.page_count, "page {no}");
        assert!(self.seen.insert(no), "page {no} is used twice");
        let start = no as usize * PAGE;
        let (page, checksum) = self.bytes[start..start + PAGE].split_at(PAGE - 4);
        let expected = crc32c(no.to_le_bytes().iter().chain(page).copied());
        assert_eq!(checksum, expected.to_le_bytes(), "page {no}");
        page.to_vec()
    }

    /// The entries of a tree, in the order of its keys.
    fn tree(&mut self, root: u32, sort: usize) -> Entries {
        let (mut entries, mut leaves, mut depths) = (Vec::new(), Vec::new(), BTreeSet::new());
        self.add(root, sort, 0, &mut entries, &mut leaves, &mut depths);
        assert!(entries.is_sorted_by(|(a, _), (b, _)| a < b));
        assert_eq!(depths.len(), 1);
        for (index, (_, next)) in leaves.iter().enumerate() {
            assert_eq!(*next, leaves.get(index + 1).map_or(0, |(no, _)| *no));
        }
        entries
    }

    fn add(
        &mut self,
        no: u32,
        sort: usize,
        depth: u32,
        entries: &mut Entries,
        leaves: &mut Vec<(u32, u32)>,
        depths: &mut BTreeSet<u32>,
    ) {
        let page = self.page(no);
        let mut header = Bytes(&page);
        let (kind, count, lowest, _) = (header.u16(), header.u16(), header.u16(), header.u16());
        let link = header.u32();
        let mut cells = Vec::new();
        for _ in 0..count {
            let start = header.u16();
            assert!(start >= lowest);
            let mut cell = Bytes(&page[start..]);
            let (key, length) = match sort {
                TABLE => (cell.u64().to_be_bytes().to_vec(), cell.u16()),
                LARGE => {
                    let (number, place) = (cell.u64().to_be_bytes(), cell.u32().to_be_bytes());
                    ([&number[..], &place].concat(), cell.u16())
                }
                _ => {
                    let (key_length, length) = (cell.u16(), cell.u16());
                    (cell.take(key_length).to_vec(), length)
                }
            };
            cells.push((key, cell.take(length).to_vec()));
        }
        if kind == sort {
            leaves.push((no, link));
            depths.insert(depth);
            entries.extend(cells);
            return;
        }
        assert_eq!(kind, sort + 1);
        for (key, content) in cells {
            let first = entries.len();
            let child = Bytes(&content).u32();
            self.add(child, sort, depth + 1, entries, leaves, depths);
            assert!(entries[first..].iter().all(|(other, _)| *other <= key));
            // What comes next has to be larger.
            let least = entries.len();
            assert!(entries[..least].last().is_none_or(|(last, _)| *last <= key));
        }
        self.add(link, sort, depth + 1, entries, leaves, depths);
    }

    /// Goes through the free pages, and returns how many trees are among them.
    fn free_pages(&mut self) -> usize {
        let (mut trees, mut next) = (0, self.first_free);
        while next != 0 {
            let page = self.page(next);
            let kind = Bytes(&page).u16();
            next = Bytes(&page[8..]).u32();
            match kind {
                3 => {}
                8 => {
                    trees += 1;
                    let count = Bytes(&page[2..]).u16();
                    let mut children = Bytes(&page[12..]);
                    (0..count).for_each(|_| self.free_child(children.u32()));
                }
                _ => panic!("a free page of kind {kind}"),
            }
        }
        trees
    }

    /// A page that was in a tree which is free now.
    fn free_child(&mut self, no: u32) {
        let page = self.page(no);
        let mut header = Bytes(&page);
        let (kind, count) = (header.u16(), header.u16());
        if [2, 5, 7].contains(&kind) {
            header.take(4);
            self.free_child(header.u32());
            for _ in 0..count {
                let mut cell = Bytes(&page[header.u16()..]);
                match kind {
                    2 => drop(cell.take(8 + 2)),
                    7 => drop(cell.take(12 + 2)),
                    _ => {
                        let length = cell.u16();
                        cell.take(2 + length);
                    }
                }
                self.free_child(cell.u32());
            }
        }
    }
}

/// The large values of a table, by their numbers.
#[derive(Default)]
struct Large(HashMap<u64, Vec<u8>>);

impl Large {
    fn new(entries: Entries) -> Large {
        let mut values: HashMap<u64, Vec<u8>> = HashMap::new();
        let mut places = HashMap::new();
        let mut next = None;
        for (key, content) in entries {
            let number = u64::from_be_bytes(key[..8].try_into().unwrap());
            let place = u32::from_be_bytes(key[8..].try_into().unwrap());
            if (number, place) == (0, 0) {
                next = Some(Bytes(&content).u64());
                continue;
            }
            assert!(number < next.unwrap());
            let expected = places.entry(number).or_insert(0);
            assert_eq!(place, *expected);
            *expected += 1;
            let value = values.entry(number).or_default();
            assert_eq!(value.len(), place as usize * 1000);
            value.extend(content);
        }
        Large(values)
    }

    /// Takes a reference, and returns the number, the length and what is stored.
    fn follow(&mut self, bytes: &mut Bytes, is_compressed: bool) -> Vec<u8> {
        let (number, length) = (bytes.u64(), bytes.u32() as usize);
        // Every value belongs to one row only.
        let stored = self.0.remove(&number).unwrap();
        if is_compressed {
            assert_eq!(stored.len(), bytes.u32() as usize);
            return decompress(&stored, length);
        }
        assert_eq!(stored.len(), length);
        stored
    }

    fn row(&mut self, content: &[u8], counts: &mut BTreeMap<u8, usize>) -> Vec<Field> {
        if content[0] == 255 {
            *counts.entry(255).or_default() += 1;
            let mut rest = Bytes(&content[1..]);
            let row = self.follow(&mut rest, false);
            assert!(rest.0.is_empty());
            return self.row(&row, counts);
        }
        let mut bytes = Bytes(content);
        let mut fields = Vec::new();
        while !bytes.0.is_empty() {
            let tag = bytes.u8();
            *counts.entry(tag).or_default() += 1;
            let text = |bytes: Vec<u8>| Field::Text(String::from_utf8(bytes).unwrap());
            fields.push(match tag {
                0 => Field::Null,
                1 => Field::Integer(bytes.u64() as i64),
                3 | 4 => Field::Boolean(tag == 4),
                8 => Field::Real(f64::from_bits(bytes.u64())),
                9 => {
                    let (scale, length) = (bytes.u8(), bytes.u8());
                    let digits = bytes.take(length.into());
                    let rest = if *digits.last().unwrap() >= 128 {
                        255
                    } else {
                        0
                    };
                    let mut all = [rest; 16];
                    all[..digits.len()].copy_from_slice(digits);
                    Field::Decimal(i128::from_le_bytes(all), scale)
                }
                14 => Field::Date(bytes.u32() as i32),
                15 => Field::Timestamp(bytes.u64() as i64),
                2 | 10 => {
                    let length = bytes.u32() as usize;
                    let content = bytes.take(length).to_vec();
                    if tag == 2 {
                        text(content)
                    } else {
                        Field::Blob(content)
                    }
                }
                6 | 12 => {
                    let (length, stored) = (bytes.u32() as usize, bytes.u32() as usize);
                    let content = decompress(bytes.take(stored), length);
                    if tag == 6 {
                        text(content)
                    } else {
                        Field::Blob(content)
                    }
                }
                5 | 7 => text(self.follow(&mut bytes, tag == 7)),
                11 | 13 => Field::Blob(self.follow(&mut bytes, tag == 13)),
                _ => panic!("a value with the byte {tag}"),
            });
        }
        fields
    }
}

fn decompress(stored: &[u8], length: usize) -> Vec<u8> {
    fn count(bytes: &mut Bytes, half: u8) -> usize {
        let mut count = half.into();
        if half == 15 {
            loop {
                let more = bytes.u8();
                count += usize::from(more);
                if more != 255 {
                    break;
                }
            }
        }
        count
    }

    let (mut bytes, mut result) = (Bytes(stored), Vec::new());
    loop {
        let step = bytes.u8();
        let taken = count(&mut bytes, step >> 4);
        result.extend(bytes.take(taken));
        if bytes.0.is_empty() {
            assert_eq!(result.len(), length);
            return result;
        }
        let back = bytes.u16();
        for _ in 0..count(&mut bytes, step & 15) + 4 {
            result.push(result[result.len() - back]);
        }
    }
}

/// What was found in a file.
#[derive(Default)]
struct Found {
    /// The names of the columns, and the rows, of each table.
    tables: BTreeMap<String, (Vec<String>, Vec<Vec<Value>>)>,
    /// Each with its columns. Those without a name are called after their table.
    indexes: BTreeSet<String>,
    views: BTreeMap<String, String>,
    /// The rules of the tables.
    rules: Vec<String>,
    /// The last numbers of the columns that get them automatically.
    last_numbers: Vec<i64>,
    /// How often each way to store a value is used in the tables.
    counts: BTreeMap<u8, usize>,
    free_trees: usize,
}

/// A table, as the catalog defines it.
struct Table {
    name: String,
    root: u32,
    values: u32,
    number: i64,
    columns: Vec<Vec<Field>>,
}

struct Index {
    name: Option<String>,
    /// The number of its table.
    table: i64,
    root: u32,
    unique: bool,
    /// Their places in the table.
    columns: Vec<usize>,
}

fn read(bytes: Vec<u8>) -> Found {
    let mut file = File::new(bytes);
    let mut found = Found::default();
    let catalog = file.tree(file.catalog, TABLE);
    let mut none = Large::default();
    let definitions = catalog.iter();
    let definitions = definitions.map(|(_, row)| none.row(row, &mut BTreeMap::new()));
    let mut definitions: Vec<_> = definitions.collect();
    let has_last = catalog[0].0 == [0; 8];
    let last = has_last.then(|| definitions.remove(0)[0].integer());
    let names = definitions.iter().filter_map(|row| match &row[..] {
        [Field::Text(name), Field::Integer(root)] => Some((root & 0xFFFF_FFFF, name.clone())),
        [Field::Text(name), Field::Integer(_), Field::Integer(number)] => {
            Some((*number, name.clone()))
        }
        _ => None,
    });
    let names: Vec<(i64, String)> = names.collect();

    let mut tables: Vec<Table> = Vec::new();
    let mut indexes: Vec<Index> = Vec::new();
    let mut numbers = Vec::new();
    let mut view = String::new();
    for row in definitions {
        use Field::{Boolean, Integer, Null, Text};
        match &row[..] {
            [Text(name), Integer(roots), number @ ..] if matches!(number, [] | [Integer(_)]) => {
                let root = *roots as u32;
                let number = number.first().map_or(root.into(), Field::integer);
                numbers.push(number);
                tables.push(Table {
                    name: name.clone(),
                    root,
                    values: (roots >> 32) as u32,
                    number,
                    columns: Vec::new(),
                });
            }
            [Text(_), Integer(_), Boolean(_), ..] => {
                tables.last_mut().unwrap().columns.push(row);
            }
            [Null, Integer(last)] => found.last_numbers.push(*last),
            [Boolean(true), name, Text(sql)] => match name {
                Null => found.rules.last_mut().unwrap().push_str(sql),
                name => found.rules.push(format!("{}: {sql}", name.text())),
            },
            [
                Boolean(false),
                Text(name),
                Integer(number),
                Integer(other),
                Integer(on_delete),
                Integer(on_update),
            ] => {
                numbers.push(*number);
                // The table may come later.
                let name_of =
                    |(number, name): &(i64, String)| (number == other).then(|| name.clone());
                let other = names.iter().find_map(name_of).unwrap();
                let rule = format!("{name}: {other}, {on_delete}, {on_update}");
                found.rules.push(rule);
            }
            [Boolean(false), Integer(column), Integer(other)] => {
                let rule = found.rules.last_mut().unwrap();
                rule.push_str(&format!(", {column} = {other}"));
            }
            [
                name @ (Text(_) | Null),
                Integer(table),
                Integer(root),
                Boolean(unique),
                Null,
                rest @ ..,
            ] => {
                assert!(matches!(rest, [] | [Boolean(_)] | [Boolean(_), _]));
                numbers.push(rest.get(1).map_or(*root, Field::integer));
                let name = (*name != Null).then(|| name.text().to_string());
                indexes.push(Index {
                    name,
                    table: *table,
                    root: *root as u32,
                    unique: *unique,
                    columns: Vec::new(),
                });
            }
            [Integer(column)] => indexes.last_mut().unwrap().columns.push(*column as usize),
            [Null, Text(name), Integer(number)] => {
                numbers.push(*number);
                view.clone_from(name);
                found.views.insert(name.clone(), String::new());
            }
            [Null, Text(sql)] => found.views.get_mut(&view).unwrap().push_str(sql),
            [Null, Boolean(true), Integer(table)] => {
                assert!(names.iter().any(|(number, _)| number == table));
            }
            [Null, Boolean(false)] | [Null, Integer(_), Text(_), Boolean(_)] => {}
            _ => panic!("a row of the catalog with {row:?}"),
        }
    }
    let count = numbers.len();
    numbers.sort();
    numbers.dedup();
    assert_eq!(numbers.len(), count);
    let last = last.unwrap_or(i64::MAX);
    assert!(numbers.iter().all(|number| (1..=last).contains(number)));

    for table in &tables {
        let mut large = match table.values {
            0 => Large::default(),
            root => Large::new(file.tree(root, LARGE)),
        };
        let mut rows = Vec::new();
        for (key, content) in file.tree(table.root, TABLE) {
            let mut row = large.row(&content, &mut found.counts);
            for column in &table.columns[row.len()..] {
                row.push(column.get(4).cloned().unwrap_or(Field::Null));
            }
            rows.push((key, row));
        }
        assert!(large.0.is_empty(), "there are values without a row");

        for index in indexes.iter().filter(|index| index.table == table.number) {
            let columns = &index.columns;
            let mut expected: Entries = rows
                .iter()
                .map(|(id, row)| {
                    let values: Vec<_> = columns.iter().map(|&column| &row[column]).collect();
                    let mut key: Vec<_> = values.iter().flat_map(|value| value.key()).collect();
                    if index.unique && values.iter().all(|value| **value != Field::Null) {
                        return (key, id.clone());
                    }
                    key.extend(id);
                    (key, Vec::new())
                })
                .collect();
            expected.sort();
            assert!(file.tree(index.root, INDEX) == expected, "{}", table.name);
            let names = columns
                .iter()
                .map(|&column| table.columns[column][0].text());
            let names: Vec<_> = names.collect();
            let name = index.name.as_ref().unwrap_or(&table.name);
            let unique = if index.unique { "unique " } else { "" };
            found
                .indexes
                .insert(format!("{unique}{name} ({})", names.join(", ")));
        }

        let is_left = |index: &usize| !table.columns[*index][0].text().is_empty();
        let left: Vec<usize> = (0..table.columns.len()).filter(is_left).collect();
        let describe = |index: &usize| {
            let column = &table.columns[*index];
            let (name, data_type) = (column[0].text(), column[1].integer());
            let needed = if column[2] == Field::Boolean(true) {
                " needed"
            } else {
                ""
            };
            let default = match column.get(3) {
                None | Some(Field::Null) => String::new(),
                Some(Field::Boolean(true)) => " always".into(),
                Some(Field::Boolean(false)) => " by default".into(),
                Some(sql) => format!(" = {}", sql.text()),
            };
            format!("{name} {data_type}{needed}{default}")
        };
        let values = |(_, row): &(Vec<u8>, Vec<Field>)| {
            let values = left.iter().map(|&index| row[index].value());
            values.collect()
        };
        let columns = left.iter().map(describe).collect();
        let rows = rows.iter().map(values).collect();
        found.tables.insert(table.name.clone(), (columns, rows));
    }
    found.free_trees = file.free_pages();
    // Every page is either in use or free.
    assert!(file.seen.into_iter().eq(0..file.page_count));
    found
}

/// A file that is deleted when dropped.
struct TempFile(PathBuf);

impl TempFile {
    fn new(name: &str) -> TempFile {
        let name = format!("tradewind-format-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        TempFile(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Makes a database that has everything that the format can have.
fn create(db: &mut Database) {
    db.execute_script(
        "CREATE TABLE ports (
             id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
             name TEXT NOT NULL UNIQUE,
             gone TEXT,
             depth REAL DEFAULT 1.5e0,
             fee DECIMAL(10, 2),
             open BOOLEAN,
             founded DATE,
             seen TIMESTAMP,
             flag BLOB,
             CONSTRAINT deep CHECK (depth > -100)
         );
         INSERT INTO ports (name, gone, depth, fee, open, founded, seen, flag) VALUES
             ('Lisbon', 'x', 17.25e0, 12.50, TRUE, DATE '1147-10-25',
                 TIMESTAMP '2027-01-02 03:04:05.678', x'00ff00'),
             ('', 'y', -4e0, -0.05, FALSE, DATE '2000-02-29',
                 TIMESTAMP '1969-12-31 23:59:59', x''),
             ('São Tomé', NULL, NULL, NULL, NULL, NULL, NULL, NULL);
         ALTER TABLE ports DROP COLUMN gone;
         ALTER TABLE ports ADD COLUMN country TEXT DEFAULT 'unknown';
         INSERT INTO ports (name, country) VALUES ('Macau', 'China');
         CREATE INDEX by_all ON ports (depth, fee, open, founded, seen, flag, country);
         CREATE TABLE ships (
             name TEXT,
             port INTEGER CONSTRAINT home REFERENCES ports ON DELETE CASCADE ON UPDATE SET NULL,
             code INTEGER GENERATED BY DEFAULT AS IDENTITY (START WITH 7),
             PRIMARY KEY (port, name)
         );
         INSERT INTO ships (name, port) VALUES ('Aurora', 1), ('Borealis', 1), ('Cutty Sark', 4);
         CREATE VIEW homes AS
             SELECT s.name, p.name AS port FROM ships s JOIN ports p ON p.id = s.port;
         CREATE VIEW all_homes AS SELECT * FROM homes;
         CREATE TABLE numbers (number INTEGER, square INTEGER);
         CREATE UNIQUE INDEX squares ON numbers (square);
         CREATE TABLE large (id INTEGER, content TEXT, bytes BLOB);
         CREATE TABLE dropped (number INTEGER);",
    )
    .unwrap();
    let long = vec!["depth < 1000"; 60].join(" AND ");
    db.execute(&format!(
        "ALTER TABLE ports ADD CONSTRAINT long CHECK ({long})"
    ))
    .unwrap();

    let columns: Vec<_> = (0..300).map(|i| format!("c{i} INTEGER")).collect();
    db.execute(&format!("CREATE TABLE wide ({})", columns.join(", ")))
        .unwrap();
    let numbers: Vec<_> = (0..300).map(|i| (i * i).to_string()).collect();
    db.execute(&format!("INSERT INTO wide VALUES ({})", numbers.join(", ")))
        .unwrap();

    db.execute("BEGIN").unwrap();
    for number in 0..600 {
        let square = match number % 50 {
            0 => Value::Null,
            _ => Value::Integer(number * number),
        };
        db.execute_with(
            "INSERT INTO numbers VALUES (?, ?)",
            &[(300 - number).into(), square],
        )
        .unwrap();
        db.execute_with("INSERT INTO dropped VALUES (?)", &[number.into()])
            .unwrap();
    }
    for (id, (content, bytes)) in large_values().into_iter().enumerate() {
        let values = [
            (id as i64).into(),
            Value::Text(content),
            Value::Blob(bytes.into()),
        ];
        db.execute_with("INSERT INTO large VALUES (?, ?, ?)", &values)
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.execute("DELETE FROM numbers WHERE number > 100")
        .unwrap();
    db.execute("DROP TABLE dropped").unwrap();
}

/// Some that are stored in each of the possible ways: in the row or not, and compressed or not.
fn large_values() -> Vec<(String, Vec<u8>)> {
    // Every byte differs in a way that can't be compressed.
    let mut state = 1u32;
    let mut noise = |count: usize| -> Vec<u8> {
        let bytes = std::iter::repeat_with(|| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        });
        bytes.take(count).collect()
    };
    let letters = |bytes: Vec<u8>| -> String {
        let letters = bytes.into_iter().map(|byte| char::from(33 + byte % 94));
        letters.collect()
    };
    let half = |mut bytes: Vec<u8>| {
        bytes.extend(bytes.clone());
        bytes
    };
    vec![
        ("short".into(), vec![1, 2, 3]),
        ("long ".repeat(700), vec![0; 2000]),
        (letters(noise(2500)), noise(3000)),
        (letters(half(noise(2000))), half(noise(2000))),
    ]
}

/// Compares what this reader finds with what should be there.
fn compare(found: &Found, db: &mut Database) {
    let columns = |table: &str| found.tables[table].0.join(", ");
    assert_eq!(
        columns("ports"),
        "id 1 needed always, name 2 needed, depth 4 = 1.5e0, fee 133637, open 3, founded 7, \
         seen 8, flag 6, country 2 = 'unknown'"
    );
    assert_eq!(
        columns("ships"),
        "name 2 needed, port 1 needed, code 1 needed by default"
    );
    assert_eq!(found.last_numbers, [9, 4]);

    let names: Vec<&String> = found.tables.keys().collect();
    assert_eq!(names, ["large", "numbers", "ports", "ships", "wide"]);
    for (name, (_, expected)) in &found.tables {
        let rows = db.query(&format!("SELECT * FROM {name}"), &[]).unwrap();
        let rows: Vec<_> = rows.map(|row| row.unwrap().into_values()).collect();
        assert!(rows == *expected, "{name}");
    }
    let large = large_values().into_iter().enumerate();
    let large = large.map(|(id, (content, bytes))| {
        let (content, bytes) = (Value::Text(content), Value::Blob(bytes.into()));
        vec![Value::Integer(id as i64), content, bytes]
    });
    assert!(large.eq(found.tables["large"].1.iter().cloned()));
    assert_eq!(found.tables["numbers"].1.len(), 400);
    // Every way to store a value is there.
    assert!(found.counts.keys().copied().eq((0..=15).chain([255])));

    let indexes: Vec<&String> = found.indexes.iter().collect();
    assert_eq!(
        indexes,
        [
            "by_all (depth, fee, open, founded, seen, flag, country)",
            "unique ports (id)",
            "unique ports (name)",
            "unique ships (port, name)",
            "unique squares (square)",
        ]
    );
    let long = vec!["depth < 1000"; 60].join(" AND ");
    assert_eq!(
        found.rules,
        [
            "home: ports, 2, 3, 1 = 0",
            "deep: depth > -100",
            &format!("long: {long}"),
        ]
    );
    assert_eq!(found.views["all_homes"], "SELECT * FROM homes");
    assert!(found.views["homes"].starts_with("SELECT s.name, p.name AS port"));
    assert!(found.free_trees > 0);
}

#[test]
fn files_are_as_documented() {
    let file = TempFile::new("new");
    let mut db = Database::open(&file.0).unwrap();
    create(&mut db);
    drop(db);
    let bytes = std::fs::read(&file.0).unwrap();
    // To make the file for another version of the format, after a change of it.
    if let Some(path) = std::env::var_os("TRADEWIND_SAVE_FORMAT") {
        std::fs::write(path, &bytes).unwrap();
    }
    compare(&read(bytes), &mut Database::open(&file.0).unwrap());
}

/// This file was made when the format had just become version 9. It has to stay as it is,
/// because every later version has to open it.
#[test]
fn a_file_of_version_9_can_be_opened() {
    let bytes = include_bytes!("data/version-9");
    let file = TempFile::new("old");
    std::fs::write(&file.0, bytes).unwrap();
    let mut db = Database::open(&file.0).unwrap();
    assert_eq!(db.check().unwrap(), []);
    compare(&read(bytes.to_vec()), &mut db);
    db.execute("INSERT INTO ports (name) VALUES ('new')")
        .unwrap();
    db.execute("INSERT INTO ships (name, port) VALUES ('new', 5)")
        .unwrap();
    let ships = db.query("SELECT * FROM all_homes", &[]).unwrap();
    assert_eq!(ships.count(), 4);
    assert_eq!(db.check().unwrap(), []);
}

/// What an early version has written mostly stays as it was when a file is upgraded.
#[test]
fn an_upgraded_file_is_as_documented() {
    let file = TempFile::new("upgraded");
    std::fs::write(&file.0, include_bytes!("data/version-5")).unwrap();
    for statement in ["SELECT 1", "CREATE TABLE new (id INTEGER PRIMARY KEY)"] {
        let mut db = Database::open(&file.0).unwrap();
        db.execute(statement).unwrap();
        drop(db);
        let found = read(std::fs::read(&file.0).unwrap());
        assert!(
            found.indexes.contains("by_depth (depth, name)"),
            "{:?}",
            found.indexes
        );
        let mut db = Database::open(&file.0).unwrap();
        for (name, (_, expected)) in &found.tables {
            let rows = db.query(&format!("SELECT * FROM {name}"), &[]).unwrap();
            let rows: Vec<_> = rows.map(|row| row.unwrap().into_values()).collect();
            assert!(rows == *expected, "{name}");
        }
    }
}

#[test]
fn the_checksum_is_as_documented() {
    assert_eq!(crc32c(*b"123456789"), 0xE306_9283);
}

"""Runs random queries in TradewindDB and in SQLite, and compares the results.

The other tests compare random queries with a model that was written along with
the engine, so both could misunderstand SQL in the same way. SQLite is an
independent check. It comes with Python, so nothing has to be installed:

    cargo build --release
    python3 tests/compare_with_sqlite.py target/release/tradewind

Each seed makes three small tables with random rows, indexes and changes, and
runs 150 queries on them. The same seed always gives the same queries.

Only SQL that means the same in both is used. Divisions and large numbers are
left out because TradewindDB reports errors where SQLite gives NULL or a
floating-point number, and booleans because SQLite has none.

SQLite has bugs too. When a result differs, SQLite runs everything again without
indexes, which should never change a result. If that gives the result of
TradewindDB, SQLite contradicts itself, so it is reported but isn't a failure.
"""

import argparse
import csv
import io
import os
import random
import sqlite3
import subprocess
import sys
import tempfile

QUERIES = 150
TABLES = {
    "t": [("a", "INTEGER"), ("b", "INTEGER"), ("s", "TEXT")],
    "u": [("a", "INTEGER"), ("c", "INTEGER"), ("s", "TEXT")],
    "v": [("b", "INTEGER"), ("c", "INTEGER"), ("w", "TEXT")],
}
INDEXES = ["t (a)", "t (b, a)", "u (c)", "u (s)", "v (b, c)", "v (w)"]
# Long enough to be compressed or stored outside of its row.
LARGE = ["ab" * 1500, "".join(chr(97 + i * i % 23) for i in range(5000))]


class Generator:
    """Makes random statements. A scope is a list of (name, table) pairs."""

    def __init__(self, seed):
        self.random = random.Random(seed)
        self.large = self.chance(0.5)

    def chance(self, probability):
        return self.random.random() < probability

    def pick(self, *options):
        return self.random.choice(options)

    def table(self):
        return self.random.choice(sorted(TABLES))

    def literal(self, kind):
        if self.chance(0.12):
            return "NULL"
        if kind == "INTEGER":
            return str(self.random.randint(-5, 12))
        return f"'{self.pick('a', 'ab', 'b', 'Ba', 'abc', 'c', 'zz')}'"

    def stored(self, kind):
        """A value for a row, which is a large text now and then."""
        if self.large and kind == "TEXT" and self.chance(0.03):
            return f"'{self.random.choice(LARGE)}'"
        return self.literal(kind)

    def column(self, scope, kind):
        return self.random.choice(
            [f"{name}.{c}" for name, table in scope for c, k in TABLES[table] if k == kind]
        )

    def value(self, scope, kind, depth=2):
        if depth == 0 or self.chance(0.5):
            return self.column(scope, kind) if self.chance(0.75) else self.literal(kind)
        if kind == "TEXT":
            column = self.column(scope, "TEXT")
            if self.chance(0.5):
                return f"({column} || {self.literal('TEXT')})"
            return f"SUBSTR({column}, 1, 1)"
        part = lambda: self.value(scope, "INTEGER", depth - 1)
        form = self.random.randint(0, 4)
        if form <= 1:
            return f"({part()} {self.pick('+', '-', '*')} {part()})"
        if form == 2:
            return f"COALESCE({part()}, {part()})"
        if form == 3:
            return f"LENGTH({self.column(scope, 'TEXT')})"
        return f"CASE WHEN {self.condition(scope, depth - 1)} THEN {part()} ELSE {part()} END"

    def condition(self, scope, depth=2):
        form = self.random.randint(0, 10)
        if depth > 0 and form <= 3:
            left, right = (self.condition(scope, depth - 1) for _ in range(2))
            return f"({left} {self.pick('AND', 'OR')} {right})"
        if depth > 0 and form == 4:
            return f"(NOT {self.condition(scope, depth - 1)})"
        kind = self.pick("INTEGER", "INTEGER", "TEXT")
        negated = self.pick("", "NOT ")
        if form == 5:
            return f"{self.column(scope, kind)} IS {negated}NULL"
        if form == 6:
            values = ", ".join(self.literal(kind) for _ in range(3))
            return f"{self.column(scope, kind)} {negated}IN ({values})"
        if form == 7:
            pattern = self.pick("a%", "%b", "_b%", "%", "B_")
            return f"{self.column(scope, 'TEXT')} {negated}LIKE '{pattern}'"
        if form == 8:
            low, high = self.random.randint(-5, 5), self.random.randint(0, 12)
            return f"{self.column(scope, 'INTEGER')} {negated}BETWEEN {low} AND {high}"
        if depth > 0 and form == 9:
            return self.subquery(scope, depth, negated)
        operator = self.pick("=", "=", "<>", "<", "<=", ">", ">=")
        return f"{self.value(scope, kind, 1)} {operator} {self.value(scope, kind, 1)}"

    def subquery(self, scope, depth, negated):
        inner = (f"q{len(scope)}", self.table())
        rest = f"FROM {inner[1]} AS {inner[0]} WHERE {self.condition(scope + [inner], depth - 1)}"
        if self.chance(0.5):
            return f"{negated}EXISTS (SELECT 1 {rest})"
        found = self.column([inner], "INTEGER")
        return f"{self.column(scope, 'INTEGER')} {negated}IN (SELECT {found} {rest})"

    def query(self):
        """A query, and whether the order of its rows is certain."""
        scope = [("x0", self.table())]
        tables = f"{scope[0][1]} AS x0"
        for i in range(1, self.pick(1, 2, 2, 3)):
            new = (f"x{i}", self.table())
            on = f"{self.column(scope, 'INTEGER')} = {self.column([new], 'INTEGER')}"
            scope.append(new)
            if self.chance(0.4):
                on += f" AND {self.condition(scope, 1)}"
            tables += f" {self.pick('JOIN', 'LEFT JOIN')} {new[1]} AS {new[0]} ON {on}"
        where = f" WHERE {self.condition(scope)}" if self.chance(0.75) else ""

        form = self.random.random()
        if form < 0.3:
            group = self.column(scope, self.pick("INTEGER", "TEXT"))
            having = f" HAVING COUNT(*) > {self.random.randint(0, 4)}" if self.chance(0.4) else ""
            return (
                f"SELECT {group} AS g, COUNT(*) AS n, SUM({self.value(scope, 'INTEGER', 1)}) AS s, "
                f"MIN({self.column(scope, 'TEXT')}) AS low, MAX({self.column(scope, 'INTEGER')}) AS high, "
                f"COUNT(DISTINCT {self.column(scope, 'INTEGER')}) AS d "
                f"FROM {tables}{where} GROUP BY {group}{having}"
            ), False
        distinct = self.pick("", "", "DISTINCT ")
        select = (
            f"SELECT {distinct}{self.value(scope, 'INTEGER')} AS p, {self.value(scope, 'TEXT')} AS q "
            f"FROM {tables}{where}"
        )
        if form < 0.45:
            combine = self.pick("UNION", "UNION ALL", "INTERSECT", "EXCEPT")
            return f"{select} {combine} SELECT {self.pick('a', 'b')}, s FROM t", False
        if form < 0.7:
            # Rows that are equal in both columns are the same, so the order is certain.
            return (
                f"{select} ORDER BY p{self.pick('', ' DESC')}, q{self.pick('', ' DESC')} "
                f"LIMIT {self.random.randint(1, 20)} OFFSET {self.random.randint(0, 4)}"
            ), True
        return select, False

    def setup(self):
        """Statements that make the tables, with rows, indexes and changes."""
        statements = []
        for table, columns in TABLES.items():
            definition = ", ".join(f"{name} {kind}" for name, kind in columns)
            statements.append(f"CREATE TABLE {table} ({definition})")
            rows = [
                "(" + ", ".join(self.stored(kind) for _, kind in columns) + ")"
                for _ in range(self.pick(0, 5, 40, 40))
            ]
            if rows:
                statements.append(f"INSERT INTO {table} VALUES {', '.join(rows)}")
        for i, index in enumerate(INDEXES):
            # A key in an index can't be larger than 1,000 bytes.
            if self.large and index in ("u (s)", "v (w)"):
                continue
            if self.chance(0.5):
                statements.append(f"CREATE INDEX i{i} ON {index}")
        for _ in range(4):
            table = self.table()
            scope = [(table, table)]
            number = self.column(scope, "INTEGER").split(".")[1]
            condition = self.condition(scope, 1)
            if self.chance(0.5):
                statements.append(f"UPDATE {table} SET {number} = {number} + 1 WHERE {condition}")
            else:
                statements.append(f"DELETE FROM {table} WHERE {condition} AND {number} > 6")
        return statements


def run_tradewind(shell, setup, queries):
    """Runs everything in one shell, and returns the rows of each query."""
    # A line between the results shows where each one ends.
    script = "".join(f"{s};\n" for s in setup)
    script += "".join(f"{q};\nSELECT 'end' AS marker;\n" for q in queries)
    with tempfile.TemporaryDirectory() as directory:
        done = subprocess.run(
            [shell, "--csv", os.path.join(directory, "compare.tradewind")],
            input=script.encode(),
            capture_output=True,
            timeout=120,
        )
    output = done.stdout.decode().replace("\r\n", "\n")
    results = output.split("marker\nend\n")[:-1]
    rows = [list(csv.reader(io.StringIO(r)))[1:] for r in results]
    error = None
    if done.returncode != 0 or len(rows) != len(queries):
        error = done.stderr.decode().strip() or f"exit status {done.returncode}"
    return rows, error


def run_sqlite(setup, queries):
    connection = sqlite3.connect(":memory:")
    # `LIKE` is case-sensitive in TradewindDB.
    connection.execute("PRAGMA case_sensitive_like = ON")
    for statement in setup:
        connection.execute(statement)
    results = [
        [["" if v is None else str(v) for v in row] for row in connection.execute(q)]
        for q in queries
    ]
    connection.close()
    return results


def shorten(text):
    for large in LARGE:
        text = text.replace(large, large[:10] + "...")
    return text


def compare(shell, seed):
    """Prints what differs for a seed.

    Returns how many problems there were, and how many bugs of SQLite.
    """
    generator = Generator(seed)
    setup = generator.setup()
    # The whole tables come first, which shows whether the changes agree.
    queries = [(f"SELECT * FROM {table}", False) for table in TABLES]
    queries += [generator.query() for _ in range(QUERIES)]
    texts = [q for q, _ in queries]

    expected = run_sqlite(setup, texts)
    found, error = run_tradewind(shell, setup, texts)
    unindexed = None
    problems = 0
    sqlite_bugs = 0
    for i, ((query, ordered), ours, theirs) in enumerate(zip(queries, found, expected)):
        if not ordered:
            ours, theirs = sorted(ours), sorted(theirs)
        if ours != theirs:
            if unindexed is None:
                without = [s for s in setup if not s.startswith("CREATE INDEX")]
                unindexed = run_sqlite(without, texts)
            again = unindexed[i] if ordered else sorted(unindexed[i])
            if ours == again:
                sqlite_bugs += 1
                print(f"\nSeed {seed} shows a bug in SQLite, whose indexes change the result: {query}")
            else:
                problems += 1
                print(f"\nSeed {seed} differs: {query}")
            print(shorten(f"  TradewindDB, {len(ours)} rows: {ours[:5]}"))
            print(shorten(f"  SQLite, {len(theirs)} rows: {theirs[:5]}"))
    if error:
        problems += 1
        print(f"\nSeed {seed} stopped: {error}")
        if len(found) < len(texts):
            print(f"  At or before: {texts[len(found)]}")
    return problems, sqlite_bugs


def main():
    parser = argparse.ArgumentParser(description="Compares TradewindDB with SQLite.")
    parser.add_argument("shell", help="the path of the tradewind program")
    parser.add_argument("--first-seed", type=int, default=0)
    parser.add_argument("--seeds", type=int, default=400, help="how many seeds to run")
    arguments = parser.parse_args()
    if arguments.seeds < 1:
        parser.error("--seeds has to be at least 1")

    shell = os.path.abspath(arguments.shell)
    first = arguments.first_seed
    problems = 0
    sqlite_bugs = 0
    for seed in range(first, first + arguments.seeds):
        found, bugs = compare(shell, seed)
        problems += found
        sqlite_bugs += bugs
        if found or bugs:
            print(f"  To repeat it: --first-seed {seed} --seeds 1")
        if problems >= 10:
            print("\nStopped after 10 problems or more.")
            break
    if problems:
        sys.exit(1)
    queries = arguments.seeds * (QUERIES + len(TABLES))
    print(f"{queries} queries gave the same results as SQLite {sqlite3.sqlite_version}.")
    if sqlite_bugs:
        print(f"For {sqlite_bugs} of them, only SQLite without indexes gave that result.")


if __name__ == "__main__":
    main()

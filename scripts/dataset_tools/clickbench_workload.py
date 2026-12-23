#!/usr/bin/env python3
import argparse
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import named_parameters  # noqa: E402
from named_parameters import Parameter  # noqa: E402

EXPERIMENT_PARAMETERS = {
    "timescaledb_chunk_interval": Parameter("3 day", "TimescaleDB: time range of one chunk of the table"),
    "timescaledb_work_mem": Parameter("1GB", "TimescaleDB: memory of one sort or hash of a query (work_mem)"),
    "timescaledb_min_parallel_table_scan_size": Parameter(
        "0", "TimescaleDB: table size from which a scan runs in parallel (min_parallel_table_scan_size)"),
}
SETTINGS = named_parameters.settings(EXPERIMENT_PARAMETERS)
ORIGIN = "These defaults are this script's own values."

QUERY_FILES = ("duckdb/queries.sql", "clickhouse/queries.sql", "timescaledb/queries.sql", "druid/queries.sql")
CREATE_FILES = ("duckdb/create.sql", "clickhouse/create.sql", "timescaledb/create.sql")
DESCRIPTION = """Write ClickBench's hits table and its 43 queries as the one-shot workload clickbench-hits,
for asapbench system-bench run comparisons/clickbench-one-shot.yaml.

The workload takes create.sql and queries.sql of duckdb/, clickhouse/ and timescaledb/, and queries.sql
of druid/, of a clone of https://github.com/ClickHouse/ClickBench. The queries have ids 1 to 43, in each
engine's dialect, as ClickBench runs them:
  TimescaleDB  the timescaledb extension in the database the comparison connects to; the table is a
               compressed hypertable, loaded from hits.parquet through the DuckDB command line with
               psql's \\copy
  Druid        EventTime is __time; loaded with SQL-based ingestion, which needs
               druid-parquet-extensions in druid.extensions.loadList
Variant approximate: the 8 queries with COUNT(DISTINCT x), with uniq(x) on ClickHouse,
APPROX_COUNT_DISTINCT(x) on Druid, and distinct_count(approx_count_distinct(x)) of the
timescaledb_toolkit extension on TimescaleDB.

The table's source file is hits.parquet, from
https://datasets.clickhouse.com/hits_compatible/athena/hits.parquet, in the comparison's
table_files_directory. ClickHouse loads it with file(), so the server's user_files_path must contain
it; Druid loads it with a local input source, so the Druid server must read the same path."""


def statement(text):
    return text[: text.rindex(";")].strip()


def workload(clickbench, duckdb):
    def read(name):
        with open(os.path.join(clickbench, name)) as file:
            return file.read()

    def queries(name):
        return [line.strip() for line in read(name).splitlines() if line.strip()]

    duckdb_queries = queries("duckdb/queries.sql")
    clickhouse_queries = queries("clickhouse/queries.sql")
    timescaledb_queries = queries("timescaledb/queries.sql")
    druid_queries = [re.sub(r"\bEventTime\b", "__time", query) for query in queries("druid/queries.sql")]
    if len({len(duckdb_queries), len(clickhouse_queries), len(timescaledb_queries), len(druid_queries)}) != 1:
        sys.exit("the queries.sql files differ in length")

    duckdb_rows = ("SELECT * REPLACE (make_date(EventDate) AS EventDate, "
                   "epoch_ms(EventTime * 1000) AS EventTime, "
                   "epoch_ms(ClientEventTime * 1000) AS ClientEventTime, "
                   "epoch_ms(LocalEventTime * 1000) AS LocalEventTime) "
                   "FROM read_parquet('{file}', binary_as_string=True)")
    csv_rows = f"COPY ({duckdb_rows}) TO '/dev/stdout' (FORMAT csv, HEADER false)"
    timescaledb_create = statement(read("timescaledb/create.sql"))
    columns = re.findall(r"^\s*(\w+)\s+(\w+)", timescaledb_create.split("(", 1)[1], re.M)
    druid_types = {"TIMESTAMP": "BIGINT", "DATE": "BIGINT", "TEXT": "VARCHAR", "VARCHAR": "VARCHAR",
                   "CHAR": "VARCHAR"}
    druid_columns = []
    for name, kind in columns:
        if name == "EventTime":
            druid_columns.append('MILLIS_TO_TIMESTAMP("EventTime" * 1000) AS __time')
        elif name == "EventDate":
            druid_columns.append(
                "TIME_FORMAT(MILLIS_TO_TIMESTAMP(\"EventDate\" * 86400000), 'yyyy-MM-dd') AS \"EventDate\"")
        elif kind.upper() == "TIMESTAMP":
            druid_columns.append(
                f"TIME_FORMAT(MILLIS_TO_TIMESTAMP(\"{name}\" * 1000), 'yyyy-MM-dd HH:mm:ss') AS \"{name}\"")
        else:
            druid_columns.append(f'"{name}"')
    druid_signature = ", ".join(f'"{name}" {druid_types.get(kind.upper(), "BIGINT")}' for name, kind in columns)
    druid_ingestion = (
        "REPLACE INTO \"hits\" OVERWRITE ALL SELECT " + ", ".join(druid_columns) +
        " FROM TABLE(EXTERN('{\"type\": \"local\", \"files\": [\"{file}\"]}', "
        "'{\"type\": \"parquet\", \"binaryAsString\": true}')) EXTEND (" + druid_signature + ")"
        " PARTITIONED BY DAY CLUSTERED BY \"CounterID\", \"EventDate\", \"UserID\", \"WatchID\"")
    count_distinct = re.compile(r'COUNT\(DISTINCT ("?\w+"?)\)', re.I)
    result = {
        "name": "clickbench-hits",
        "queries": [],
        "data": [],
        "tables": [{
            "name": "hits",
            "file_name": "hits.parquet",
            "url": "https://datasets.clickhouse.com/hits_compatible/athena/hits.parquet",
            "rows": 99997497,
            "load_statements": [
                {"dialect": "DuckDb", "statements": [
                    statement(read("duckdb/create.sql")),
                    f"INSERT INTO hits {duckdb_rows}",
                ]},
                {"dialect": "ClickHouse", "statements": [
                    statement(read("clickhouse/create.sql")),
                    "INSERT INTO hits SELECT * FROM file('{file}', Parquet)",
                ]},
                {"dialect": "PostgreSql", "statements": [
                    "CREATE EXTENSION IF NOT EXISTS timescaledb",
                    "CREATE EXTENSION IF NOT EXISTS timescaledb_toolkit",
                    timescaledb_create,
                    "SELECT create_hypertable('hits', 'eventtime', "
                    f"chunk_time_interval => interval '{SETTINGS.timescaledb_chunk_interval}', "
                    "create_default_indexes => false)",
                    "ALTER TABLE hits SET (timescaledb.compress, timescaledb.compress_segmentby = '', "
                    "timescaledb.compress_orderby = 'counterid, userid, eventtime')",
                    "ALTER DATABASE :\"DBNAME\" SET timescaledb.enable_chunk_skipping TO ON",
                    f"ALTER DATABASE :\"DBNAME\" SET work_mem TO '{SETTINGS.timescaledb_work_mem}'",
                    "ALTER DATABASE :\"DBNAME\" SET min_parallel_table_scan_size "
                    f"TO '{SETTINGS.timescaledb_min_parallel_table_scan_size}'",
                    "SET timescaledb.enable_chunk_skipping TO ON",
                    f"SET work_mem TO '{SETTINGS.timescaledb_work_mem}'",
                    f"SET min_parallel_table_scan_size TO '{SETTINGS.timescaledb_min_parallel_table_scan_size}'",
                    "SELECT enable_chunk_skipping('hits', 'counterid')",
                    "\\copy hits FROM PROGRAM '" + f'{duckdb} -c "{csv_rows}"'.replace("'", "''") + "' WITH (FORMAT csv)",
                    "SELECT count(compress_chunk(chunk, if_not_compressed => true)) FROM show_chunks('hits') chunk",
                    "VACUUM FREEZE ANALYZE hits",
                ]},
                {"dialect": "Druid", "statements": [druid_ingestion]},
            ],
        }],
        "one_shot_queries": [],
    }
    for number, texts in enumerate(zip(duckdb_queries, clickhouse_queries, timescaledb_queries, druid_queries), 1):
        query = {
            "id": str(number),
            "texts": [
                {"language": "Sql", "text": text, "dialect": dialect}
                for dialect, text in zip(("DuckDb", "ClickHouse", "PostgreSql", "Druid"), texts)
            ],
        }
        approximate = [
            {"language": "Sql", "text": count_distinct.sub(replacement, text), "dialect": dialect}
            for dialect, text, replacement in (
                ("ClickHouse", texts[1], r"uniq(\1)"),
                ("PostgreSql", texts[2], r"distinct_count(approx_count_distinct(\1))"),
                ("Druid", texts[3], r"APPROX_COUNT_DISTINCT(\1)"),
            )
            if count_distinct.search(text)
        ]
        if approximate:
            query["variants"] = {"approximate": approximate}
        result["one_shot_queries"].append(query)
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=DESCRIPTION, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("clickbench", help="a clone of https://github.com/ClickHouse/ClickBench")
    parser.add_argument("--duckdb-program", default="duckdb",
                        help="the DuckDB command line psql runs to read hits.parquet when TimescaleDB loads the "
                             "table [duckdb, found on PATH]")
    parser.add_argument("--output", help="the workload file to write, for example workloads/clickbench-hits.json; "
                                         "its directory is created if missing [standard output]; "
                                         + named_parameters.WORKLOAD_HELP)
    named_parameters.add_experiment_argument(parser, EXPERIMENT_PARAMETERS, ORIGIN)
    args = parser.parse_args(argv)
    for name, value in args.parameter:
        if "'" in value:
            parser.error(f"--parameter {name}: a value holds no quotation mark")
    named_parameters.use(SETTINGS, EXPERIMENT_PARAMETERS, args.parameter)
    for name in CREATE_FILES + QUERY_FILES:
        if not os.path.isfile(os.path.join(args.clickbench, name)):
            sys.exit(f"no {name} in {args.clickbench}")
    text = json.dumps(workload(args.clickbench, args.duckdb_program), indent=1) + "\n"
    if args.output is None:
        sys.stdout.write(text)
        return
    directory = os.path.dirname(args.output)
    if directory:
        os.makedirs(directory, exist_ok=True)
    with open(args.output, "w") as file:
        file.write(text)
    named_parameters.write_used(named_parameters.path_beside_workload(args.output), __file__, vars(SETTINGS))


if __name__ == "__main__":
    main()

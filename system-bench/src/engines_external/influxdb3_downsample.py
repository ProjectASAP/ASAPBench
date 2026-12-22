# InfluxDB 3 processing-engine plugin of sketch-bench's InfluxDB 3 adapter
# (`influxdb3.downsampled` arms): runs each downsampling query it is given
# over the database's raw tables and writes the rows into a downsampled table,
# as the downsampling plugins of the InfluxDB 3 docs do from a scheduled
# trigger. The adapter calls it through a request trigger at each data-time
# boundary, after the rows up to that boundary were written.
#
# Request body (JSON):
#   {"jobs": [{"sql": "SELECT job, bucket_ms, sum(value) AS v FROM ...",
#              "table": "downsampled_q1",
#              "keys": ["job"],
#              "fields": [["v", false]]}]}
# Each row of `sql` becomes one line of `table`: its `keys` as tags (a null
# key is left out), its `fields` (name, integer?) as fields, at time
# `bucket_ms`. Answers {"tables": {"downsampled_q1": {"rows": 10,
# "tags": ["job"]}}}: the rows written and the tags any row carried.
#
# The writes are buffered and flushed when the call returns, before the
# HTTP answer, so the rows are queryable when the adapter's call ends.
import json


def process_request(influxdb3_local, query_parameters, request_headers, request_body, args=None):
    body = json.loads(request_body)
    tables = {}
    for job in body["jobs"]:
        rows = influxdb3_local.query(job["sql"])
        written = tables.setdefault(job["table"], {"rows": 0, "tags": []})
        for row in rows:
            line = LineBuilder(job["table"])
            for key in job["keys"]:
                value = row.get(key)
                if value is not None and value != "":
                    line.tag(key, str(value))
                    if key not in written["tags"]:
                        written["tags"].append(key)
            for name, integer in job["fields"]:
                if integer:
                    line.int64_field(name, int(row[name]))
                else:
                    line.float64_field(name, float(row[name]))
            line.time_ns(int(row["bucket_ms"]) * 1000000)
            influxdb3_local.write(line)
            written["rows"] += 1
    return {"tables": tables}

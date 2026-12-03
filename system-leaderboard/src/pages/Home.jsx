import { useMemo } from "react";
import { Link } from "react-router-dom";
import { useBenchmarkData } from "../hooks/useBenchmarkData";
import { descriptionOf, nameOf } from "../utils/catalog";
import { querySetsOf } from "../utils/querySets";
import "./QuerySet.css";

function Home() {
  const { records, catalog, title, description, localSources } =
    useBenchmarkData();
  const sets = useMemo(() => querySetsOf(records, catalog), [records, catalog]);
  const benchmarks = [...new Set(sets.map((s) => s.benchmark))];

  return (
    <div className="page">
      <h1>{title ?? "System Leaderboard"}</h1>
      <p className="section-note">
        {description ??
          "Each query set is compared on its own: the systems and configurations that ran its queries, which of them are exact and which approximate, and what each approximate one is compared with. Nothing is ranked across query sets."}
      </p>
      <p className="section-note">
        <strong>Open local results</strong> (top right) reads result files in
        this browser only, beside the published ones: nothing is uploaded or
        kept after a reload.
      </p>

      {benchmarks.map((benchmark) => (
        <section key={benchmark}>
          <h2>{nameOf(catalog, "benchmark", { benchmark })}</h2>
          {descriptionOf(catalog, "benchmark", { benchmark }) && (
            <p className="section-note">
              {descriptionOf(catalog, "benchmark", { benchmark })}
            </p>
          )}
          <ul className="set-list">
            {sets
              .filter((s) => s.benchmark === benchmark)
              .map((s) => {
                const local = s.sources.some((name) => localSources.has(name));
                return (
                  <li key={s.key} className="set-card">
                    <h3>
                      <Link
                        to={`/sets/${encodeURIComponent(s.benchmark)}/${encodeURIComponent(s.workload)}`}
                      >
                        {nameOf(catalog, "workload", s)}
                      </Link>
                      {local && <span className="cell-sub"> (local)</span>}
                    </h3>
                    <div className="cell-sub">
                      {s.queries.length} queries · {s.exact.length} exact ·{" "}
                      {s.approximate.length} approximate
                    </div>
                    {descriptionOf(catalog, "workload", s) && (
                      <p className="cell-sub">
                        {descriptionOf(catalog, "workload", s)}
                      </p>
                    )}
                  </li>
                );
              })}
          </ul>
        </section>
      ))}
    </div>
  );
}

export default Home;

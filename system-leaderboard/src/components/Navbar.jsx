import { useRef } from "react";
import { Link } from "react-router-dom";
import { useBenchmarkData } from "../hooks/useBenchmarkData";

const linkStyle = { color: "white", textDecoration: "none" };

const PAGES = [["/", "Query sets"]];

function Navbar() {
  const { title, addLocalFiles } = useBenchmarkData();
  const input = useRef(null);

  return (
    <nav
      style={{
        background: "#222",
        padding: "15px",
        display: "flex",
        flexWrap: "wrap",
        alignItems: "center",
        gap: "20px",
      }}
    >
      <strong style={{ color: "white" }}>
        {title ?? "System Leaderboard"}
      </strong>
      {PAGES.map(([to, label]) => (
        <Link key={to} to={to} style={linkStyle}>
          {label}
        </Link>
      ))}
      <button
        type="button"
        onClick={() => input.current?.click()}
        title="Read result files in this browser only: nothing is uploaded or stored, and a reload forgets them"
        style={{
          marginLeft: "auto",
          padding: "6px 12px",
          borderRadius: "6px",
          border: "1px solid #888",
          background: "#333",
          color: "white",
          cursor: "pointer",
        }}
      >
        Open local results
      </button>
      <input
        ref={input}
        type="file"
        accept=".jsonl,.json"
        multiple
        style={{ display: "none" }}
        onChange={(e) => {
          const files = [...(e.target.files ?? [])];
          e.target.value = "";
          if (files.length > 0) addLocalFiles(files);
        }}
      />
    </nav>
  );
}

export default Navbar;

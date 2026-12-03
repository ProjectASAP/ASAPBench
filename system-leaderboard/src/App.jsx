import { Routes, Route } from "react-router-dom";
import Navbar from "./components/Navbar";
import Home from "./pages/Home";
import QuerySet from "./pages/QuerySet";
import ResultDetails from "./pages/ResultDetails";
import SourcesBar from "./components/SourcesBar";
import { BenchmarkDataProvider } from "./context/BenchmarkDataContext";
import DataHealthGate from "./components/DataHealthGate";

function App() {
  return (
    <BenchmarkDataProvider>
      <Navbar />
      <SourcesBar />

      <DataHealthGate>
        <Routes>
          <Route path="/" element={<Home />} />
          <Route path="/sets/:benchmark/:workload" element={<QuerySet />} />
          <Route path="/results/:index" element={<ResultDetails />} />
        </Routes>
      </DataHealthGate>
    </BenchmarkDataProvider>
  );
}

export default App;

import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "../../branding/tokens/tokens.css";
import "./fonts.css";
import "./app.css";
import { App } from "./App";

const root = document.getElementById("root");
if (!root) throw new Error("missing #root element");

createRoot(root).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

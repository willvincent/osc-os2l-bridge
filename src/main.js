import { mount } from "svelte";
import "./app.css";
import App from "./App.svelte";

// Dev-only: lets the UI run in a plain browser. The DEV guard is replaced with `false` in production builds,
// so the mock is dropped from the bundle.
if (import.meta.env.DEV && !window.__TAURI_INTERNALS__) {
  await import("./dev-mock.js");
}

export default mount(App, { target: document.getElementById("app") });

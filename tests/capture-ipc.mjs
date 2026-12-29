// Capture the app's actual top-level invoke arguments without starting a web view.
import { mock } from "bun:test";
const calls = {};
mock.module("@tauri-apps/api/core", () => ({
  invoke: async (name, args) => { calls[name] = args; },
}));
const api = await import("../src/lib/api.ts");
await api.bootstrap("review", "fixture password", "Review");
await api.importDonorsCsv("first_name,last_name\nReview,Donor\n", "Consent");
console.log(JSON.stringify(calls));

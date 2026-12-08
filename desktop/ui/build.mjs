import { build } from "esbuild";
import { copyFile, readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";

const defaultsFile = new URL("local-defaults.json", import.meta.url);
const defaults = process.argv.includes("--distribution") ? {} : await readFile(defaultsFile, "utf8").then(JSON.parse, error => {
  if (error.code === "ENOENT") return {};
  throw error;
});
const workspace = defaults.workspace ?? "";
if (typeof workspace !== "string" || (workspace && !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i.test(workspace))) {
  throw new Error("Invalid workspace in local-defaults.json");
}

await build({
  absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
  entryPoints: ["src/main.jsx"],
  outfile: "dist/assets/main.js",
  bundle: true,
  platform: "browser",
  format: "esm",
  jsx: "automatic",
  minify: true,
  sourcemap: false,
  define: { __MATINIER_DEFAULT_WORKSPACE__: JSON.stringify(workspace) },
});

await copyFile(new URL("index.html", import.meta.url), new URL("dist/index.html", import.meta.url));

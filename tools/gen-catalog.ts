/**
 * Writes catalog.json: every BosBooks API endpoint, read from the server's own code, so the CLI
 * can't drift from it by hand. Run it inside a BosBooks checkout (see tools/gen-catalog.sh).
 *
 * For each file under src/routes/api it takes the methods, the op each one calls, the query
 * parameters it reads and the zod schema it validates the body with, as JSON Schema.
 */
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = process.cwd();
const out = process.argv[2]!;
const load = (p: string) => import(pathToFileURL(path.join(root, p)).href);
const ts = createRequire(path.join(root, "package.json"))("typescript");
const { z } = await import(
  pathToFileURL(createRequire(path.join(root, "package.json")).resolve("zod")).href
);
const { ops } = await load("src/server/ops/index.ts");
const domain = await load("src/server/ops/domain-resources.ts");
const db = await load("src/db/schema.ts");

/** Endpoints other servers call, or a browser is sent to: no person or script runs them. */
const NOT_FOR_PEOPLE = /^\/api\/(\{_\}|webhooks\/|mcp|auth\/\{_\}|.*\/callback$|auth\/oidc\/start)/;

const routesDir = path.join(root, "src/routes/api");
const files = (readdirSync(routesDir, { recursive: true }) as string[])
  .filter((f) => f.endsWith(".ts") && !f.endsWith(".test.ts"))
  .sort();

/** JSON Schema without the noise a reader (or an agent paying per token) doesn't need. */
function slim(v: any): any {
  if (Array.isArray(v)) return v.map(slim);
  if (!v || typeof v !== "object") return v;
  const o: any = {};
  for (const [k, x] of Object.entries(v)) {
    if (k === "$schema" || k === "additionalProperties" || k === "maxLength") continue;
    if ((k === "maximum" || k === "minimum") && Math.abs(Number(x)) >= Number.MAX_SAFE_INTEGER) continue;
    o[k] = slim(x);
  }
  if (o.anyOf) {
    const rest = o.anyOf.filter((s: any) => s.type !== "null");
    if (rest.length === 1) return { ...o, ...rest[0], anyOf: undefined, nullable: true };
  }
  return o;
}
const jsonSchema = (schema: any) =>
  slim(z.toJSONSchema(schema, { unrepresentable: "any", io: "input" }));

const problems: string[] = [];

/** The value of a schema expression in a route file: an imported name, a local const, `.pick()` … */
async function evaluate(expr: any, source: any, file: string): Promise<any> {
  const scope: Record<string, any> = { z };
  for (const st of source.statements) {
    if (!ts.isImportDeclaration(st) || st.importClause?.isTypeOnly) continue;
    const from = st.moduleSpecifier.text;
    if (!from.startsWith(".")) continue;
    const names = (st.importClause?.namedBindings?.elements ?? []).map((e: any) => e.name.text);
    if (!names.some((n: string) => new RegExp(`\\b${n}\\b`).test(source.text.split("Route =")[1] ?? "")))
      continue;
    const target = path.relative(root, path.resolve(path.dirname(file), `${from}.ts`));
    if (target === "src/server/rpc.ts") continue;
    try {
      const mod = await load(target);
      for (const n of names) scope[n] = mod[n];
    } catch {
      // A module that only loads in the Worker; its names stay undefined and are reported below.
    }
  }
  const run = (code: string) => new Function(...Object.keys(scope), `return (${code})`)(...Object.values(scope));
  for (const st of source.statements) {
    if (!ts.isVariableStatement(st)) continue;
    for (const d of st.declarationList.declarations) {
      if (d.name.text === "Route" || !d.initializer) continue;
      try {
        scope[d.name.text] = run(d.initializer.getText(source));
      } catch {
        // Not a schema.
      }
    }
  }
  return run(expr.getText(source));
}

type Param = { name: string; type?: string; also?: string[] };
const endpoints: any[] = [];

for (const rel of files) {
  const file = path.join(routesDir, rel);
  const text = readFileSync(file, "utf8");
  const source = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, true);
  const apiPath = `/api/${rel.slice(0, -3)}`
    .replace(/\/index$/, "")
    .replace(/\$([A-Za-z]\w*)/g, "{$1}")
    .replace(/\/\$$/, "/{_}");
  if (NOT_FOR_PEOPLE.test(apiPath)) continue;

  // The comment above `export const Route` documents the endpoint.
  const routeStatement = source.statements.find((s: any) => /export const Route\b/.test(s.getText(source)));
  const docs = (ts.getLeadingCommentRanges(text, routeStatement?.pos ?? 0) ?? [])
    .map((r: any) => text.slice(r.pos, r.end))
    .filter((c: string) => c.startsWith("/**"));
  const doc = (docs.at(-1) ?? "")
    .replace(/^\/\*\*|\*\/$/g, "")
    .replace(/^\s*\* ?/gm, "")
    .replace(/\s+/g, " ")
    .trim();

  const handlers: Array<{ method: string; node: any }> = [];
  (function walk(n: any) {
    if (
      (ts.isPropertyAssignment(n) || ts.isShorthandPropertyAssignment(n) || ts.isMethodDeclaration(n)) &&
      /^(GET|POST|PUT|PATCH|DELETE)$/.test(n.name.getText(source))
    )
      handlers.push({ method: n.name.text, node: n });
    else ts.forEachChild(n, walk);
  })(source);

  for (const { method, node } of handlers) {
    // A handler written as a named function (`GET: handle`) is described by the whole file.
    const own = node.initializer && !ts.isIdentifier(node.initializer) ? node : source;
    const code = own.getText(source);
    const op = /call(?:Db|DbPage|DbList|Op|Streamed)?(?:<[^>]*>)?\(\s*request,\s*"([\w.]+)"/.exec(code)?.[1];
    const query: Param[] = [];
    for (const m of code.matchAll(/\bquery(Int|Flag|Value)?\(\s*request,\s*((?:"\w+"(?:,\s*)?)+)\)/g)) {
      const names = [...m[2]!.matchAll(/"(\w+)"/g)].map((x) => x[1]!);
      const known = query.find((q) => names.includes(q.name));
      if (known) continue;
      query.push({
        name: names[0]!,
        ...(m[1] === "Int" ? { type: "integer" } : m[1] === "Flag" ? { type: "boolean" } : {}),
        ...(names.length > 1 ? { also: names.slice(1) } : {}),
      });
    }
    for (const m of code.matchAll(/searchParams\.get\("(\w+)"\)/g))
      if (!query.some((q) => q.name === m[1])) query.push({ name: m[1]! });

    let body: any;
    let call: any;
    (function walk(n: any) {
      if (ts.isCallExpression(n) && n.expression.getText(source) === "readJson") call ??= n;
      ts.forEachChild(n, walk);
    })(own);
    if (call?.arguments[1]) {
      try {
        body = jsonSchema(await evaluate(call.arguments[1], source, file));
      } catch (err) {
        const input = op && ops[op]?.input;
        if (input) body = jsonSchema(input);
        else problems.push(`${method} ${apiPath}: ${(err as Error).message}`);
      }
    }
    const upload = /readUpload|readStatement|readBodyBytes|isMultipart|UploadStart|request\.body/.test(code);

    // Choices for path and query values come from the op's own input schema.
    const input = op && ops[op]?.input ? jsonSchema(ops[op].input).properties ?? {} : {};
    const withChoices = (p: Param) => {
      const s = input[p.name];
      const values = s?.enum ?? s?.anyOf?.find((x: any) => x.enum)?.enum;
      return { ...p, ...(values ? { enum: values } : {}) };
    };
    endpoints.push({
      method,
      path: apiPath,
      op: op ?? null,
      access: (op && ops[op]?.access) ?? null,
      doc,
      params: [...apiPath.matchAll(/\{(\w+)\}/g)].map((m) => withChoices({ name: m[1]! })),
      query: query.map(withChoices),
      ...(body ? { body } : {}),
      ...(upload ? { upload: true } : {}),
    });
  }
}

/** One short name per endpoint: the server's op name, or the path where several share an op. */
const uses = new Map<string, number>();
for (const e of endpoints) if (e.op) uses.set(e.op, (uses.get(e.op) ?? 0) + 1);
for (const e of endpoints) {
  const fromPath = e.path.slice(5).replace(/\/\{\w+\}/g, "").replaceAll("/", ".");
  const verb = { GET: "get", POST: "post", PUT: "put", PATCH: "patch", DELETE: "delete" }[e.method as "GET"];
  e.name = e.op && uses.get(e.op) === 1 ? e.op : `${fromPath}.${verb}`;
}
const taken = new Map<string, any>();
for (const e of endpoints) {
  if (taken.has(e.name)) e.name += `.by-${e.params.at(-1)?.name ?? e.method.toLowerCase()}`;
  if (taken.has(e.name)) problems.push(`two endpoints are named ${e.name}`);
  taken.set(e.name, e);
}

/**
 * The record types of /api/resources and the fields each has: the server takes any JSON there and
 * ignores a key it doesn't know, so the CLI needs the names to catch a typo before it is sent.
 */
const orm = createRequire(path.join(root, "package.json"))("drizzle-orm");
const columnsOf = (table: any): string[] => {
  try {
    return Object.keys(orm.getTableColumns(table) ?? {});
  } catch {
    return [];
  }
};
const repo = readFileSync(path.join(root, "src/server/repositories/resources.ts"), "utf8");
const list = /ALL_RESOURCE_NAMES[^[]*\[([\s\S]*?)\]/.exec(repo)![1]!;
const resources: Record<string, string[]> = {};
for (const [, name] of list.matchAll(/"(\w+)"/g)) {
  const table = (db as any)[name!] ?? (db as any)[name === "otherIncome" ? "otherIncomes" : ""];
  resources[name!] = table ? columnsOf(table) : [];
}
const accepted = new Set([...repo.matchAll(/\b(?:body|b|input|value|v|line|l|raw)\.([A-Za-z_]\w*)/g)].map((m) => m[1]!));
const actions = Object.fromEntries(
  Object.entries(domain.ACTION_RESOURCES as Record<string, string[]>).map(([a, on]) => [a, on]),
);

const reports = [...(await load("src/server/repositories/reports.ts")).KNOWN_REPORT_TYPES].sort();
const sections = [...(await load("src/server/settings-store.ts")).SETTINGS_SECTIONS];
for (const e of endpoints)
  for (const p of e.params) {
    if (e.path.startsWith("/api/reports/") && p.name === "type") p.enum = reports;
    if (e.path === "/api/settings/{section}") p.enum = sections;
  }

const pkg = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8"));
endpoints.sort((a, b) => a.name.localeCompare(b.name));
writeFileSync(
  out,
  `${JSON.stringify({ bosbooks: pkg.version, endpoints, resources, accepted: [...accepted].sort(), actions })}\n`,
);
console.log(
  `${endpoints.length} endpoints, ${endpoints.filter((e) => e.body).length} with a body schema, ${Object.keys(resources).length} record types → ${out}`,
);
for (const p of problems) console.error(`! ${p}`);
process.exit(problems.length ? 1 : 0);

import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import ts from "typescript";

const source = readFileSync(
  new URL("../src/components/Settings/AccountServerUrlSettings.tsx", import.meta.url),
  "utf8",
);
const compiled = ts.transpileModule(source, {
  compilerOptions: {
    module: ts.ModuleKind.CommonJS,
    target: ts.ScriptTarget.ES2022,
    jsx: ts.JsxEmit.ReactJSX,
  },
}).outputText;
const nodeRequire = createRequire(import.meta.url);
const accounts = [
  { id: "first", userName: "First", serverUrl: "https://first.example" },
  { id: "second", userName: "Second", serverUrl: "https://second.example" },
];

function harness(updateAccountServerUrl) {
  const states = [];
  let cursor = 0;
  let reloads = 0;
  const doubles = {
    react: {
      useState(initial) {
        const index = cursor++;
        if (!(index in states)) states[index] = initial;
        return [
          states[index],
          (next) => {
            states[index] = typeof next === "function" ? next(states[index]) : next;
          },
        ];
      },
    },
    "../../api/tauri": { updateAccountServerUrl },
    "../../i18n": { useI18n: () => ({ t: (key) => key }) },
  };
  const module = { exports: {} };
  const require = (name) => {
    if (name in doubles) return doubles[name];
    assert.ok(!name.startsWith("."), `unexpected local import: ${name}`);
    return nodeRequire(name);
  };
  new Function("require", "module", "exports", "window", compiled)(
    require,
    module,
    module.exports,
    { location: { reload: () => reloads++ } },
  );
  return {
    render() {
      cursor = 0;
      return module.exports.AccountServerUrlSettings({ accounts });
    },
    get reloads() {
      return reloads;
    },
  };
}

function findAll(node, type) {
  if (!node || typeof node !== "object") return [];
  if (Array.isArray(node)) return node.flatMap((child) => findAll(child, type));
  return [...(node.type === type ? [node] : []), ...findAll(node.props?.children, type)];
}

test("each account has its own URL draft and unchanged addresses cannot be saved", () => {
  const app = harness(() => assert.fail("must not save while rendering"));
  const tree = app.render();
  const inputs = findAll(tree, "input");
  assert.deepEqual(
    inputs.map((node) => node.props.value),
    accounts.map((a) => a.serverUrl),
  );
  assert.ok(findAll(tree, "button").every((node) => node.props.disabled));
  inputs[1].props.onChange({ currentTarget: { value: "https://new.example" } });
  const next = app.render();
  assert.deepEqual(
    findAll(next, "input").map((node) => node.props.value),
    [accounts[0].serverUrl, "https://new.example"],
  );
  assert.deepEqual(
    findAll(next, "button").map((node) => node.props.disabled),
    [true, false],
  );
});

test("saving targets only the edited account and reloads only after persistence succeeds", async () => {
  const calls = [];
  let complete;
  const app = harness((...args) => {
    calls.push(args);
    return new Promise((resolve) => {
      complete = resolve;
    });
  });
  findAll(app.render(), "input")[1].props.onChange({
    currentTarget: { value: " https://new.example/ " },
  });
  let prevented = false;
  findAll(app.render(), "form")[1].props.onSubmit({
    preventDefault() {
      prevented = true;
    },
  });
  assert.ok(prevented);
  assert.deepEqual(calls, [["second", "https://new.example/"]]);
  assert.equal(app.reloads, 0);
  assert.ok(findAll(app.render(), "input").every((node) => node.props.disabled));
  complete({});
  await new Promise(setImmediate);
  assert.equal(app.reloads, 1);
});

test("a failed save stays on the page, exposes the error and permits retry", async () => {
  const app = harness(async () => {
    throw new Error("account not found");
  });
  findAll(app.render(), "input")[0].props.onChange({
    currentTarget: { value: "https://new.example" },
  });
  findAll(app.render(), "form")[0].props.onSubmit({ preventDefault() {} });
  await new Promise(setImmediate);
  const tree = app.render();
  assert.equal(app.reloads, 0);
  const alert = findAll(tree, "p").find((node) => node.props.role === "alert");
  assert.ok(alert.props.children.includes("Error: account not found"));
  assert.equal(findAll(tree, "button")[0].props.disabled, false);
  assert.equal(findAll(tree, "input")[0].props["aria-describedby"], alert.props.id);
  assert.equal(findAll(tree, "input")[0].props.value, "https://new.example");
});

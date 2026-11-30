import assert from "node:assert/strict";
import test from "node:test";
import { act } from "react";
import { m } from "../src/paraglide/messages.js";
import { find, navigate, press, renderApp, serveApp, settle, type } from "./render.mjs";

const machine = {
  host: "login", workDir: "/projectnb/herbdl/work", sccProject: "herbdl", pe: "omp", slots: 16,
  timeLimit: "12h", gpus: 1, gpuType: "L40S", hosts: [{ host: "login" }],
};

const field = (label) => find("label", label).querySelector("input");

const open = async (own) => {
  const patched = [];
  serveApp({
    "GET /api/projects": () => ({ projects: [{ id: "p", name: "Project", repoPath: "/work/p" }] }),
    "GET /api/settings/compute": () => ({
      defaultBackend: "sge", defaultFlavor: null, projectDefault: { backend: "sge" },
      targets: [{ id: "sge", configured: true, enabled: true, summary: "" }],
    }),
    "GET /api/settings/lit-sources": () => ({ alphaxiv: true, openalex: true, biorxiv: true, pubmed: true }),
    "GET /api/settings/sge": () => machine,
    "GET /api/projects/p/settings": () => ({ sge: own }),
    "PATCH /api/projects/p/settings": (init) => {
      patched.push(JSON.parse(init.body));
      return { sge: JSON.parse(init.body).sge };
    },
  });
  await renderApp("/projects/p/tasks/new");
  await navigate("/projects/p/settings/project");
  await settle();
  return patched;
};

test("a project's Grid Engine fields show the machine's value until the project sets its own", async () => {
  const patched = await open({ sccProject: "cs599dg" });

  assert.equal(field(m.settings_page_scc_project()).value, "cs599dg");
  assert.equal(field(m.settings_page_work_dir()).value, "");
  assert.equal(field(m.settings_page_work_dir()).placeholder, machine.workDir);
  assert.equal(field(m.settings_page_cores()).placeholder, "16");

  await type(field(m.settings_page_work_dir()), " /projectnb/cs599dg/farid ");
  await press("Enter", field(m.settings_page_work_dir()));
  await act(settle);
  assert.deepEqual(patched, [{ sge: { sccProject: "cs599dg", workDir: "/projectnb/cs599dg/farid" } }]);
});

test("a project's Grid Engine core count must be a whole number", async () => {
  const patched = await open({});
  await type(field(m.settings_page_cores()), "many");
  await press("Enter", field(m.settings_page_cores()));
  await act(settle);

  assert.deepEqual(patched, []);
  assert.ok(document.body.textContent.includes(m.settings_page_counts_must_be_whole_numbers()));
});

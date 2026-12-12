// A guided example, not a browser query engine. The CLI block below the
// walkthrough reproduces these rows and the complete query.
const requests = [
  { path: "/search",  status: 200, ms: 86 },
  { path: "/health",  status: 200, ms: 12 },
  { path: "/upload",  status: 503, ms: 240 },
  { path: "/reports", status: 200, ms: 175 },
  { path: "/login",   status: 200, ms: 48 },
];

const successful = requests.filter(row => row.status === 200);
const ordered = [...successful].sort((a, b) => b.ms - a.ms);
const slowest = ordered.slice(0, 2);
const steps = [
  ["Source", "Start with all five requests.", requests],
  ["Filter", "Keep status 200. The failed upload drops out.", successful],
  ["Order", "Sort by milliseconds, slowest first.", ordered],
  ["Limit", "Keep the first two requests.", slowest],
  ["Project", "Return only the path and time for each request.", slowest],
];

const workbench = document.querySelector("#walkthrough");
const clauses = [...workbench.querySelectorAll(".pipeline button")];
const previous = document.querySelector("#previous");
const next = document.querySelector("#next");
let current = 0;

function showStep(index) {
  current = index;
  const [operation, explanation, rows] = steps[index];
  const last = index === steps.length - 1;
  clauses.forEach((button, i) => button.setAttribute("aria-pressed", String(i === index)));
  previous.disabled = index === 0;
  next.querySelector("span").textContent = last ? "Start over" : "Next step";

  document.querySelector("#row-count").textContent = rows.length + " rows";
  document.querySelector("#status").hidden = last;
  const body = workbench.querySelector("tbody");
  body.replaceChildren();
  for (const request of rows) {
    const row = body.insertRow();
    row.insertCell().textContent = request.path;
    if (!last) row.insertCell().textContent = request.status;
    const time = row.insertCell();
    time.textContent = request.ms;
    time.style.setProperty("--fraction", request.ms / 240);
  }
  document.querySelector("#progress").textContent = "0" + (index + 1) + " / 0" + steps.length;
  document.querySelector("#operation").textContent = operation;
  document.querySelector("#explanation").textContent = explanation;
}

clauses.forEach((button, index) => button.addEventListener("click", () => showStep(index)));
previous.addEventListener("click", () => showStep(current - 1));
next.addEventListener("click", () => showStep((current + 1) % steps.length));
showStep(0);
workbench.hidden = false;

for (const button of document.querySelectorAll("[data-copy]")) {
  const label = button.querySelector("span");
  const original = label.textContent;
  const source = document.getElementById(button.dataset.copy);
  let timer;
  button.hidden = false;
  button.addEventListener("click", async () => {
    clearTimeout(timer);
    try {
      await navigator.clipboard.writeText(source.textContent);
      label.textContent = "Copied";
      const method = source.closest("[data-install]")?.dataset.install;
      if (method && button.dataset.copy !== "query") window.lf?.("track", "install.copy", { method });
    } catch {
      window.getSelection().selectAllChildren(source);
      source.scrollIntoView({ block: "center" });
      label.textContent = "Selected";
    }
    timer = setTimeout(() => { label.textContent = original; }, 2400);
  });
}

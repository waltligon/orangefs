const invoke = window.__TAURI__?.core?.invoke;

async function rpc(method, params) {
  if (!invoke) {
    return { error: "panel is not running inside Tauri" };
  }
  return invoke("agent_rpc", { method, params: params || {} });
}

function show(name) {
  document.querySelectorAll(".view").forEach((el) => el.classList.add("hidden"));
  document.getElementById(name).classList.remove("hidden");
}

document.querySelectorAll("nav button").forEach((btn) => {
  btn.addEventListener("click", () => show(btn.dataset.view));
});

document.getElementById("preview").onclick = async () => {
  const url = document.getElementById("url").value;
  const result = await rpc("join.begin", { url });
  document.getElementById("preview-out").textContent = JSON.stringify(result, null, 2);
  if (result.org) document.getElementById("org").textContent = result.org;
};

document.getElementById("confirm").onclick = async () => {
  const url = document.getElementById("url").value;
  // join.confirm waits for the browser sign-in. The agent service cannot
  // open a browser in this session, so poll for its sign-in URL and open it.
  let opened = false;
  const poll = setInterval(async () => {
    if (opened) return;
    const pending = await rpc("join.pending", {});
    if (pending && pending.url) {
      opened = true;
      try { await invoke("open_auth_url", { url: pending.url }); } catch (e) { console.error(e); }
    }
  }, 500);
  let result;
  try {
    result = await rpc("join.confirm", { url, headless: false });
  } finally {
    clearInterval(poll);
  }
  document.getElementById("preview-out").textContent = JSON.stringify(result, null, 2);
  refresh();
};

document.getElementById("leave").onclick = async () => {
  await rpc("leave", {});
  refresh();
};

document.getElementById("renew").onclick = async () => {
  await rpc("renew", {});
  refresh();
};

document.getElementById("diag").onclick = async () => {
  const result = await rpc("diag.export", {});
  document.getElementById("diag-out").textContent = JSON.stringify(result, null, 2);
};

async function refresh() {
  const status = await rpc("status.get", {});
  document.getElementById("status-out").textContent = JSON.stringify(status, null, 2);
  document.getElementById("org").textContent = status.org || "Not joined";
  const alert = document.getElementById("alert");
  alert.classList.add("hidden");
  if (status.revoked) {
    alert.textContent = "This device or subject is revoked.";
    alert.classList.remove("hidden");
  } else if (status.cert_exp) {
    const left = status.cert_exp - Math.floor(Date.now() / 1000);
    document.getElementById("expiry").textContent =
      "Certificate expires in " + Math.max(left, 0) + " seconds";
    if (left < 3600) {
      alert.textContent = left < 600
        ? "Certificate expires in less than 10 minutes."
        : "Certificate expires in less than 1 hour.";
      alert.classList.remove("hidden");
    }
  }
  const profiles = await rpc("profiles.list", {});
  const list = document.getElementById("mount-list");
  list.innerHTML = "";
  (profiles || []).forEach((p) => {
    const li = document.createElement("li");
    li.textContent = (p.org || p.profile_id) + " seq " + p.seq + " (" + p.state + ")";
    list.appendChild(li);
  });
}

(async () => {
  const pending = invoke ? await invoke("pending_join_url") : null;
  if (pending) document.getElementById("url").value = pending;
})();
refresh();
setInterval(refresh, 30000);

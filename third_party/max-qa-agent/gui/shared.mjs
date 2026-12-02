import { apiResponse } from "./protocol.mjs";

export const $ = id => document.getElementById(id);
let toastTimer;

export function loadPreference(key, fallback) {
  try { return localStorage.getItem(`max-harness:${key}`) ?? fallback; }
  catch (error) { console.warn("无法读取界面偏好", error); return fallback; }
}

export function savePreference(key, value) {
  try { localStorage.setItem(`max-harness:${key}`, value); }
  catch (error) { console.warn("无法保存界面偏好", error); toast("浏览器不允许保存界面偏好"); }
}

export function toast(message) {
  $("toast").textContent = message;
  $("toast").hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { $("toast").hidden = true; }, 4000);
}

export function showError(error) {
  console.error(error);
  $("errorText").textContent = error.message || String(error);
  $("errorBanner").hidden = false;
}

export function report(action) {
  return (...args) => Promise.resolve().then(() => action(...args)).catch(showError);
}

export async function api(path, options = {}) {
  const response = await apiResponse(path, options);
  if (response.status === 204) return null;
  return response.headers.get("content-type")?.includes("application/json") ? response.json() : response;
}

export function icon(name) {
  return `<svg aria-hidden="true"><use href="#i-${name}"/></svg>`;
}

const themes = [
  ["莓果云朵", "#9169f5", "#ff7bab", "#f0eaff"], ["柠檬汽水", "#d9a026", "#67cfac", "#fff8d9"],
  ["海盐蓝莓", "#6485ee", "#63cde0", "#eaf1ff"], ["蜜桃乌龙", "#f07880", "#f5b45f", "#fff0e7"],
  ["薄荷棉花糖", "#48bd9a", "#9bdd9a", "#e8f9f1"], ["葡萄软糖", "#9b63df", "#ed79bc", "#f4eafe"],
  ["橘子海", "#f18b48", "#ffca66", "#fff1df"], ["晴空汽水", "#4d9be8", "#86d9ec", "#e8f5ff"],
  ["樱花拿铁", "#e884a2", "#bc91e9", "#fff0f5"], ["青柠苏打", "#82bb3f", "#41c99a", "#f0f8df"],
  ["晚霞泡泡", "#f16f8f", "#a777e8", "#fff0f6"], ["极光薄荷", "#32aaad", "#7588ec", "#e8f8f7"],
];
function setTheme(index) {
  const theme = themes[index] ?? themes[0];
  const root = document.documentElement.style;
  root.setProperty("--accent", theme[1]);
  root.setProperty("--accent2", theme[2]);
  root.setProperty("--soft", theme[3]);
  for (const [i, button] of [...$("paletteGrid").children].entries()) {
    button.classList.toggle("active", themes[i] === theme);
    button.setAttribute("aria-pressed", String(themes[i] === theme));
  }
  savePreference("theme", String(themes.indexOf(theme)));
}
for (const [index, theme] of themes.entries()) {
  const button = document.createElement("button");
  button.className = "palette-option";
  button.style.setProperty("--swatch-a", theme[1]);
  button.style.setProperty("--swatch-b", theme[2]);
  button.title = theme[0];
  button.setAttribute("aria-label", theme[0]);
  button.addEventListener("click", () => setTheme(index));
  $("paletteGrid").append(button);
}
setTheme(Number(loadPreference("theme", "0")));
$("paletteButton").addEventListener("click", () => {
  $("palettePopover").hidden = !$("palettePopover").hidden;
  $("paletteButton").setAttribute("aria-expanded", String(!$("palettePopover").hidden));
});
document.addEventListener("click", event => {
  if (!event.target.closest("#palettePopover, #paletteButton")) {
    $("palettePopover").hidden = true;
    $("paletteButton").setAttribute("aria-expanded", "false");
  }
});
document.addEventListener("keydown", event => {
  if (event.key === "Escape") {
    $("palettePopover").hidden = true;
    $("paletteButton").setAttribute("aria-expanded", "false");
  }
});
$("dismissError").addEventListener("click", () => { $("errorBanner").hidden = true; });
window.addEventListener("pageshow", event => { if (event.persisted) location.reload(); });

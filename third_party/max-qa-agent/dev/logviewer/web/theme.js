(() => {
  const preferenceKey = "context-lens.theme";
  const root = document.documentElement;
  const colorScheme = document.querySelector('meta[name="color-scheme"]');

  function parseTheme(value) {
    if (value === null || value === "dark") return "dark";
    if (value === "light") return "light";
    console.warn("保存的主题偏好无效，使用默认暗色模式。");
    return "dark";
  }

  function updateControls() {
    const label = root.dataset.theme === "dark" ? "亮色模式" : "暗色模式";
    for (const button of document.querySelectorAll("[data-theme-toggle]")) {
      button.querySelector("[data-theme-label]").textContent = label;
      button.setAttribute("aria-label", `切换到${label}`);
      button.title = `切换到${label}`;
    }
  }

  function applyTheme(theme) {
    root.dataset.theme = theme;
    colorScheme.content = theme;
    updateControls();
  }

  let initialTheme = "dark";
  try {
    initialTheme = parseTheme(window.localStorage.getItem(preferenceKey));
  } catch (error) {
    if (!(error instanceof DOMException && error.name === "SecurityError")) throw error;
    console.warn("无法读取主题偏好，使用默认暗色模式。", error);
  }
  applyTheme(initialTheme);

  document.addEventListener("DOMContentLoaded", updateControls, { once: true });
  document.addEventListener("click", (event) => {
    if (!(event.target instanceof Element) || !event.target.closest("[data-theme-toggle]")) return;
    const theme = root.dataset.theme === "dark" ? "light" : "dark";
    applyTheme(theme);
    try {
      window.localStorage.setItem(preferenceKey, theme);
    } catch (error) {
      if (!(error instanceof DOMException && ["SecurityError", "QuotaExceededError"].includes(error.name))) throw error;
      console.warn("无法保存主题偏好，本次切换仍已生效。", error);
    }
  });
  window.addEventListener("storage", (event) => {
    if (event.key === preferenceKey || event.key === null) applyTheme(parseTheme(event.newValue));
  });
})();

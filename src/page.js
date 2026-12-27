// Runs before the page is drawn, so the saved theme doesn't flash in late.
// Storage can be off in a browser; the page then always opens light.
const root = document.documentElement;
let theme = "light";
try {
  theme = localStorage.getItem("theme") === "dark" ? "dark" : "light";
} catch {}
root.dataset.pageTheme = theme;

document.addEventListener("DOMContentLoaded", () => {
  const button = document.getElementById("theme");
  const label = () => {
    button.textContent = theme === "dark" ? "Light" : "Dark";
  };
  label();
  button.addEventListener("click", () => {
    theme = theme === "dark" ? "light" : "dark";
    root.dataset.pageTheme = theme;
    label();
    try {
      localStorage.setItem("theme", theme);
    } catch {}
  });

  // Asks first where that's needed, and sends a form once on a double click.
  let sent = 0;
  document.addEventListener("submit", (event) => {
    const question = event.target.dataset.confirm;
    const again = Date.now() - sent < 1000;
    if (again || (question && !confirm(question))) {
      event.preventDefault();
    } else {
      sent = Date.now();
    }
  });
});

const form = document.getElementById("login-form");
const input = document.getElementById("login-password");
const errorText = document.getElementById("login-error");
const button = document.getElementById("login-submit");

form.addEventListener("submit", async (e) => {
  e.preventDefault();
  errorText.textContent = "";
  button.disabled = true;
  button.textContent = "Giriş yapılıyor…";
  try {
    const resp = await fetch("api/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ password: input.value }),
      credentials: "same-origin",
    });
    if (resp.ok) {
      window.location.replace("./");
      return;
    }
    const data = await resp.json().catch(() => null);
    errorText.textContent = (data && data.error) || "Giriş yapılamadı.";
    input.select();
  } catch {
    errorText.textContent = "Siteye ulaşılamadı. Biraz sonra tekrar dene.";
  }
  button.disabled = false;
  button.textContent = "Giriş yap";
});

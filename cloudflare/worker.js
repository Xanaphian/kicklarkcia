// xanaphian.com/larkcia → bu bilgisayardaki klip sitesinin şifreli (uzak erişim) portu.
// Şifre, oturum ve deneme sınırı uygulamanın kendisindedir; Worker yalnızca isteği iletir.
const HEDEF = "http://127.0.0.1:4952";
const KAPALI = `<!doctype html><html lang="tr"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>kicklarkcia</title><body style="background:#0e0f0f;color:#eee;font-family:system-ui;display:grid;place-items:center;height:100vh;margin:0">
<div style="text-align:center;padding:24px"><h1 style="font-size:22px">Klip sitesi şu an kapalı</h1><p style="color:#aaa">Sitenin çalıştığı bilgisayar kapalı olabilir. Biraz sonra tekrar dene.</p></div>`;

export default {
  async fetch(istek, env) {
    const u = new URL(istek.url);
    if (u.protocol !== "https:") {
      u.protocol = "https:";
      return Response.redirect(u.href, 301);
    }
    const basliklar = new Headers(istek.headers);
    basliklar.delete("host");
    // Ziyaretçinin gönderdiği değer her zaman ezilir; deneme sınırı bu adrese göre sayar.
    basliklar.set("x-kicklarkcia-adres", istek.headers.get("cf-connecting-ip") || "");
    const govdeVar = !["GET", "HEAD"].includes(istek.method);
    try {
      return await env.APP.fetch(`${HEDEF}${u.pathname}${u.search}`, {
        method: istek.method,
        headers: basliklar,
        body: govdeVar ? istek.body : null,
        redirect: "manual",
      });
    } catch {
      return new Response(KAPALI, {
        status: 503,
        headers: { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" },
      });
    }
  },
};

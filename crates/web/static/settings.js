import {
  createReceiverToken,
  deleteReceiverToken,
  getReceiver,
  getRemote,
  getSettings,
  setRemotePassword,
  signOut,
  updateSettings,
} from "./api.js";
import { el, makeButton, setButtonBusy } from "./format.js";
import { createIcon } from "./icons.js";

export function createSettingsView(ctx) {
  const container = el("div", "settings-view");
  let saved = ctx.state.settings ? structuredClone(ctx.state.settings) : null;
  let draft = saved ? structuredClone(saved) : null;
  let loading = !saved;
  let loadError = null;
  let saving = false;
  let destroyed = false;
  let lowDisk = false;

  const refs = {};
  const remoteSection = el("section", "settings-group remote-access");
  remoteSection.hidden = true;
  const receiverSection = el("section", "settings-group remote-access");
  receiverSection.hidden = true;
  loadRemote();
  loadReceiver();

  /** Shown only on a low-disk server; `newToken` is visible once, right after it was made. */
  async function loadReceiver(newToken = null) {
    let info;
    try {
      info = await getReceiver();
    } catch {
      return;
    }
    if (destroyed || !info.low_disk) return;
    lowDisk = true;
    if (refs.fullHdWrap) refs.fullHdWrap.hidden = true;
    receiverSection.hidden = false;
    receiverSection.replaceChildren(
      el("h2", "settings-group-title", "Kliplerin bilgisayarına inmesi")
    );

    let text = "Kapalı. Açmak için anahtar oluştur ve bilgisayarındaki programa yapıştır.";
    if (info.has_token) {
      text = info.last_seen
        ? `Açık. Bilgisayarın en son ${new Date(info.last_seen * 1000).toLocaleString("tr-TR")} bağlandı.`
        : "Anahtar var, bilgisayarın henüz bağlanmadı.";
    }
    receiverSection.appendChild(el("p", "field-hint", text));

    if (newToken) {
      const field = el("div", "form-field");
      const label = el("label", "field-label", "Yeni anahtar");
      label.htmlFor = "receiver-token";
      const input = el("input", "input");
      input.id = "receiver-token";
      input.readOnly = true;
      input.value = newToken;
      input.addEventListener("focus", () => input.select());
      field.append(
        label,
        input,
        el("p", "field-hint", "Şimdi kopyala, bir daha gösterilmez. Kimseyle paylaşma.")
      );
      receiverSection.appendChild(field);
    }

    const row = el("div", "remote-actions");
    const create = makeButton({
      variant: "secondary",
      label: info.has_token ? "Yeni anahtar oluştur" : "Anahtar oluştur",
      onClick: async () => {
        if (
          info.has_token &&
          !window.confirm("Eski anahtar çalışmaz olur, bilgisayarındaki programa yenisini yazman gerekir. Devam edilsin mi?")
        ) {
          return;
        }
        try {
          loadReceiver((await createReceiverToken()).token);
        } catch (err) {
          ctx.toast(err.message || "Anahtar oluşturulamadı.", true);
        }
      },
    });
    row.appendChild(create);
    if (info.has_token) {
      row.appendChild(
        makeButton({
          variant: "quiet",
          label: "Anahtarı iptal et",
          onClick: async () => {
            if (!window.confirm("Klipler artık bilgisayarına inmez. Anahtar iptal edilsin mi?")) return;
            try {
              await deleteReceiverToken();
              loadReceiver();
            } catch (err) {
              ctx.toast(err.message || "Anahtar iptal edilemedi.", true);
            }
          },
        })
      );
    }
    receiverSection.appendChild(row);
  }

  /** Kept outside render(), so a half-typed password survives saving other settings. */
  async function loadRemote() {
    let info;
    try {
      info = await getRemote();
    } catch {
      return;
    }
    if (destroyed) return;
    remoteSection.replaceChildren(el("h2", "settings-group-title", "İnternetten erişim"));
    remoteSection.hidden = false;

    if (info.remote) {
      const out = makeButton({
        variant: "secondary",
        label: "Çıkış yap",
        onClick: async () => {
          await signOut().catch(() => {});
          window.location.replace("giris");
        },
      });
      const row = el("div", "remote-actions");
      row.appendChild(out);
      remoteSection.appendChild(row);
      return;
    }

    let text = "Şu an kapalı. Siteye yalnızca bu bilgisayardan girilebilir.";
    if (info.public_url) {
      text = info.password_set
        ? `Açık: ${info.public_url}`
        : `${info.public_url} adresine şifre belirlenene kadar kimse giremez.`;
    }
    if (info.locked_sec > 0) {
      text += " Çok fazla yanlış deneme olduğu için giriş geçici olarak durdu. Yeni şifre yazmak bunu kaldırır.";
    }
    remoteSection.appendChild(el("p", "field-hint", text));

    const form = el("form", "form-field");
    const label = el("label", "field-label", info.password_set ? "Yeni şifre" : "Şifre");
    label.htmlFor = "set-remote-password";
    const input = el("input", "input");
    input.type = "password";
    input.id = "set-remote-password";
    input.autocomplete = "new-password";
    input.minLength = 6;
    input.maxLength = 128;
    input.required = true;
    const button = makeButton({ variant: "secondary", label: "Şifreyi kaydet" });
    button.type = "submit";
    const show = makeButton({
      variant: "quiet",
      label: "Göster",
      onClick: () => {
        const hidden = input.type === "password";
        input.type = hidden ? "text" : "password";
        show.textContent = hidden ? "Gizle" : "Göster";
      },
    });
    const row = el("div", "remote-actions");
    row.append(button, show);
    form.append(
      label,
      input,
      el(
        "p",
        "field-hint",
        "En az 6 karakter. Şifreyi bilen herkes klipleri görebilir, düzenleyebilir ve silebilir; uzun bir şifre seç. Değiştirince herkesin yeniden giriş yapması gerekir."
      ),
      row
    );
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      setButtonBusy(button, true, "Kaydediliyor…");
      try {
        await setRemotePassword(input.value);
        ctx.toast("Şifre kaydedildi.");
        loadRemote();
      } catch (err) {
        ctx.toast(err.message || "Şifre kaydedilemedi.", true);
        setButtonBusy(button, false);
      }
    });
    remoteSection.appendChild(form);
  }

  function isDirty() {
    if (!saved || !draft) return false;
    return JSON.stringify(saved) !== JSON.stringify(draft);
  }

  async function initLoad() {
    render();
    try {
      const fresh = await getSettings();
      if (destroyed) return;
      saved = structuredClone(fresh);
      if (!draft || !isDirty()) {
        draft = structuredClone(fresh);
      }
      ctx.state.settings = fresh;
      loading = false;
      loadError = null;
      render();
    } catch (err) {
      if (destroyed) return;
      loading = false;
      loadError = err.message || "Ayarlar yüklenemedi.";
      render();
    }
  }

  function render() {
    if (destroyed) return;
    container.replaceChildren();

    const head = el("div", "page-head");
    head.appendChild(el("h1", "page-title", "Ayarlar"));
    container.appendChild(head);

    if (loading) {
      for (let i = 0; i < 4; i++) {
        container.appendChild(el("div", "skeleton skeleton-row"));
      }
      return;
    }

    if (loadError || !draft) {
      const box = el("div", "state-box");
      box.appendChild(createIcon("alert", "icon icon-lg"));
      box.appendChild(el("h2", "state-title", "Ayarlar yüklenemedi"));
      box.appendChild(el("p", "state-desc", loadError || "Beklenmeyen hata."));
      box.appendChild(
        makeButton({
          variant: "secondary",
          label: "Tekrar dene",
          icon: "refresh",
          onClick: () => initLoad(),
        })
      );
      container.appendChild(box);
      return;
    }

    const form = el("form", "settings-form");
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      handleSave();
    });

    // Group 1: Kanal ve indirme
    const g1 = el("section", "settings-group");
    g1.appendChild(el("h2", "settings-group-title", "Kanal ve kontrol"));
    const grid1 = el("div", "form-grid");

    grid1.appendChild(
      buildTextField({
        id: "set-channel",
        label: "Kick kanal adı",
        hint: "kick.com adresinden sonraki kullanıcı adı.",
        value: draft.channel,
        onInput: (v) => {
          draft.channel = v.trim();
          updateSaveBar();
        },
      })
    );

    grid1.appendChild(
      buildNumberField({
        id: "set-poll",
        label: "Kontrol sıklığı (saniye)",
        hint: "Yeni biten yayınlar bu aralıkta aranır (30 – 86400).",
        value: draft.poll_interval_sec,
        min: 30,
        max: 86400,
        step: 10,
        onInput: (v) => {
          draft.poll_interval_sec = v;
          updateSaveBar();
        },
      })
    );

    const fullHdWrap = el("div", "form-field is-full");
    // A low-disk server never downloads a whole stream.
    fullHdWrap.hidden = lowDisk;
    refs.fullHdWrap = fullHdWrap;
    const fullHdLabel = el("label", "checkbox-row");
    const fullHdCb = document.createElement("input");
    fullHdCb.type = "checkbox";
    fullHdCb.id = "set-full-hd";
    fullHdCb.checked = Boolean(draft.full_hd_download);
    fullHdCb.addEventListener("change", () => {
      draft.full_hd_download = fullHdCb.checked;
      updateSaveBar();
    });
    const fullHdCopy = el("div", "checkbox-copy");
    fullHdCopy.append(
      el("span", "checkbox-title", "Tüm yayını 1080p indir"),
      el(
        "p",
        "field-hint",
        "Kapalıyken analiz için yalnızca 360p iner; 1080p sadece seçilen klip bölümleri için indirilir."
      )
    );
    fullHdLabel.append(fullHdCb, fullHdCopy);
    fullHdWrap.appendChild(fullHdLabel);
    grid1.appendChild(fullHdWrap);

    g1.appendChild(grid1);
    form.appendChild(g1);

    // Group 2: Analiz
    const g2 = el("section", "settings-group");
    g2.appendChild(el("h2", "settings-group-title", "Analiz"));
    const grid2 = el("div", "form-grid");

    const backendField = el("div", "form-field");
    const backendLabel = el("label", "field-label", "Analiz yöntemi");
    backendLabel.htmlFor = "set-backend";
    const backendSelect = el("select", "select");
    backendSelect.id = "set-backend";
    const optAgy = el("option", null, "Antigravity CLI (agy — anahtar gerekmez)");
    optAgy.value = "agy";
    const optApi = el("option", null, "Gemini API (GEMINI_API_KEY ile)");
    optApi.value = "gemini_api";
    backendSelect.append(optAgy, optApi);
    backendSelect.value = draft.analysis_backend;
    backendField.append(
      backendLabel,
      backendSelect,
      el("p", "field-hint", "Varsayılan yöntem yerel agy oturumudur.")
    );
    grid2.appendChild(backendField);

    const agyModelField = buildTextField({
      id: "set-agy-model",
      label: "Antigravity modeli",
      hint: "Boş bırakılırsa agy varsayılan modeli kullanılır.",
      value: draft.agy_model || "",
      placeholder: "Varsayılan",
      onInput: (v) => {
        draft.agy_model = v.trim();
        updateSaveBar();
      },
    });
    agyModelField.hidden = draft.analysis_backend !== "agy";
    grid2.appendChild(agyModelField);

    const geminiModelField = buildTextField({
      id: "set-gemini-model",
      label: "Gemini API modeli",
      hint: "GEMINI_API_KEY ortam değişkeniyle kullanılır.",
      value: draft.gemini_model || "",
      onInput: (v) => {
        draft.gemini_model = v.trim();
        updateSaveBar();
      },
    });
    geminiModelField.hidden = draft.analysis_backend !== "gemini_api";
    grid2.appendChild(geminiModelField);

    backendSelect.addEventListener("change", () => {
      draft.analysis_backend = backendSelect.value;
      agyModelField.hidden = draft.analysis_backend !== "agy";
      geminiModelField.hidden = draft.analysis_backend !== "gemini_api";
      updateSaveBar();
    });

    g2.appendChild(grid2);
    form.appendChild(g2);

    // Group 3: Klip uzunluğu
    const g3 = el("section", "settings-group");
    g3.appendChild(el("h2", "settings-group-title", "Klip süresi"));
    const grid3 = el("div", "form-grid");

    grid3.appendChild(
      buildNumberField({
        id: "set-min-clip",
        label: "En kısa klip (saniye)",
        hint: "Otomatik seçimde bu süreden kısa adaylar elenir.",
        value: draft.min_clip_sec,
        min: 5,
        max: 300,
        step: 1,
        onInput: (v) => {
          draft.min_clip_sec = v;
          updateSaveBar();
        },
      })
    );

    grid3.appendChild(
      buildNumberField({
        id: "set-max-clip",
        label: "En uzun klip (saniye)",
        hint: "Yalnızca otomatik seçimi sınırlar; elle keserken serbesttir.",
        value: draft.max_clip_sec,
        min: 5,
        max: 600,
        step: 1,
        onInput: (v) => {
          draft.max_clip_sec = v;
          updateSaveBar();
        },
      })
    );

    g3.appendChild(grid3);
    form.appendChild(g3);

    // Group 4 (LAST): Dikey düzenler
    const g4 = el("section", "settings-group");
    g4.appendChild(el("h2", "settings-group-title", "Dikey düzenler"));
    const grid4 = el("div", "form-grid");

    const layoutField = el("div", "form-field is-full");
    const layoutLabel = el("label", "field-label", "Varsayılan klip düzeni");
    layoutLabel.htmlFor = "set-layout";
    const layoutSelect = el("select", "select");
    layoutSelect.id = "set-layout";
    const layouts = [
      ["wide", "Geniş (16:9 orijinal, önerilen)"],
      ["larkcia", "Dikey — siyah zemin ve başlık (larkcia)"],
      ["blur", "Dikey — bulanık arka plan (blur)"],
      ["split", "Dikey — bölünmüş ekran (split)"],
    ];
    for (const [val, txt] of layouts) {
      const opt = el("option", null, txt);
      opt.value = val;
      layoutSelect.appendChild(opt);
    }
    layoutSelect.value = draft.default_layout;
    layoutField.append(
      layoutLabel,
      layoutSelect,
      el(
        "p",
        "field-hint",
        "Geniş düzen yeniden kodlama yapmadan anında keser. Dikey düzenler yalnızca yeni klipleri etkiler."
      )
    );
    grid4.appendChild(layoutField);

    // Camera rectangle fields — shown ONLY when `split` layout is chosen!
    const camWrap = el("div", "form-field is-full");
    camWrap.hidden = draft.default_layout !== "split";
    camWrap.appendChild(el("span", "field-label", "Kamera alanı (0 – 1 arası oran)"));
    const camGrid = el("div", "camera-grid");
    for (const [key, lbl] of [
      ["x", "Sol (x)"],
      ["y", "Üst (y)"],
      ["w", "Genişlik (w)"],
      ["h", "Yükseklik (h)"],
    ]) {
      camGrid.appendChild(
        buildNumberField({
          id: `set-cam-${key}`,
          label: lbl,
          value: draft.camera_rect[key],
          min: 0,
          max: 1,
          step: 0.01,
          float: true,
          onInput: (v) => {
            draft.camera_rect[key] = v;
            updateSaveBar();
          },
        })
      );
    }
    camWrap.append(
      camGrid,
      el(
        "p",
        "field-hint",
        "Bölünmüş ekranda üst yarıya alınacak kamera kutusunun video üzerindeki konumu."
      )
    );
    grid4.appendChild(camWrap);

    layoutSelect.addEventListener("change", () => {
      draft.default_layout = layoutSelect.value;
      camWrap.hidden = draft.default_layout !== "split";
      updateSaveBar();
    });

    g4.appendChild(grid4);
    form.appendChild(g4);
    container.appendChild(form);
    container.appendChild(receiverSection);
    container.appendChild(remoteSection);

    // Sticky save bar — shown ONLY when something changed
    const saveBar = el("div", "sticky-savebar");
    saveBar.hidden = true;
    const inner = el("div", "sticky-savebar-inner");
    inner.appendChild(
      el("span", "sticky-savebar-text", "Kaydedilmemiş ayar değişiklikleri var")
    );
    const barActions = el("div", "sticky-savebar-actions");
    const revertBtn = makeButton({
      variant: "quiet",
      label: "Geri al",
      onClick: () => {
        draft = structuredClone(saved);
        render();
      },
    });
    const saveBtn = makeButton({
      variant: "primary",
      label: "Ayarları kaydet",
      icon: "check",
      onClick: () => handleSave(),
    });
    refs.saveBar = saveBar;
    refs.saveBtn = saveBtn;
    barActions.append(revertBtn, saveBtn);
    inner.appendChild(barActions);
    saveBar.appendChild(inner);
    container.appendChild(saveBar);

    updateSaveBar();
  }

  function updateSaveBar() {
    if (!refs.saveBar) return;
    refs.saveBar.hidden = !isDirty();
  }

  async function handleSave() {
    if (saving || !draft) return;
    saving = true;
    setButtonBusy(refs.saveBtn, true, "Kaydediliyor…");
    try {
      const updated = await updateSettings(draft);
      if (destroyed) return;
      saved = structuredClone(updated);
      draft = structuredClone(updated);
      ctx.state.settings = updated;
      ctx.toast("Ayarlar kaydedildi.");
      ctx.refreshStatus();
      render();
    } catch (err) {
      if (destroyed) return;
      ctx.toast(err.message || "Ayarlar kaydedilemedi.", true);
      setButtonBusy(refs.saveBtn, false);
    } finally {
      saving = false;
    }
  }

  function buildTextField({ id, label, hint, value, placeholder = "", onInput }) {
    const field = el("div", "form-field");
    const lbl = el("label", "field-label", label);
    lbl.htmlFor = id;
    const input = el("input", "input");
    input.type = "text";
    input.id = id;
    input.value = value ?? "";
    if (placeholder) input.placeholder = placeholder;
    input.addEventListener("input", () => onInput(input.value));
    field.append(lbl, input);
    if (hint) field.appendChild(el("p", "field-hint", hint));
    return field;
  }

  function buildNumberField({
    id,
    label,
    hint,
    value,
    min,
    max,
    step,
    float = false,
    onInput,
  }) {
    const field = el("div", "form-field");
    const lbl = el("label", "field-label", label);
    lbl.htmlFor = id;
    const input = el("input", "input tabular");
    input.type = "number";
    input.id = id;
    input.min = String(min);
    input.max = String(max);
    input.step = String(step);
    input.value = String(value ?? "");
    input.addEventListener("input", () => {
      const parsed = float ? parseFloat(input.value) : parseInt(input.value, 10);
      if (Number.isFinite(parsed)) onInput(parsed);
    });
    field.append(lbl, input);
    if (hint) field.appendChild(el("p", "field-hint", hint));
    return field;
  }

  initLoad();

  return {
    el: container,
    hasUnsavedChanges() {
      return isDirty();
    },
    destroy() {
      destroyed = true;
    },
  };
}

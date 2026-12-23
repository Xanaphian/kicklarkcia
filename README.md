# kicklarkcia

`kicklarkcia`, bir Kick kanalındaki (varsayılan `kick.com/larkcia`) yayın bittiğinde kaydı indirir, bilgisayarda oturumu açık Antigravity CLI (`agy`) ile analiz ederek öne çıkan sohbet, tepki ve komik anları bulur, klipleri hazırlar ve yerel bir web arayüzünde sunar.

Varsayılan modda **API anahtarı gerekmez**. Kaydın tamamı analiz için yalnızca 360p indirilir; 1080p yalnızca seçilen kliplerin 30 saniye öncesi ve 30 saniye sonrası paylı bölümleri için indirilir (aynı anda en fazla 3 bölüm indirmesi). İstenirse Ayarlar'dan "Tüm yayını 1080p indir" açılabilir.

Varsayılan klip düzeni **`wide`** (orijinal 16:9 görüntü, en fazla 1080p, yeniden kodlamadan `-c copy` akış kopyası) olarak gelir; böylece klipler yayıncının kendi kurgusuna hazır biçimde anında kesilir. İstenirse dikey düzenler (`larkcia`, `blur`, `split`) de klip düzenleyiciden veya Ayarlar'dan seçilebilir.

Klipler hiçbir platformda kendiliğinden paylaşılmaz; tüm izleme, ince ayar, başlık düzenleme, indirme ("Klibi indir" ve "Paylı indir") ve silme işlemleri yerel web arayüzünden yapılır.

## Gereksinimler

- **Rust** araç takımı (`cargo`, `rustc`, edition 2021)
- **Antigravity CLI (`agy`)** (`PATH` içinde kurulu ve oturumu açık) — API anahtarı gerekmez
- **yt-dlp** (`curl-cffi` desteğiyle birlikte, `PATH` içinde)
- **ffmpeg** ve **ffprobe** (`PATH` içinde)

Eksik bir araç durumunda sunucu yine de açılır ve eksikler arayüzün üst kısmında uyarı olarak gösterilir.

## Antigravity (`agy`) oturumu açma

Varsayılan analiz yöntemi `agy` olduğu için `GEMINI_API_KEY` tanımlamanıza gerek yoktur. İlk kullanımdan önce terminalde bir kez şu komutu çalıştırıp hesabınızla giriş yapmanız yeterlidir:

```powershell
agy
```

Oturum açık olduğu sürece `kicklarkcia` 20 dakikalık düşük boyutlu parçaları `agy` ile izletir. Kota dolduğunda iş hata vermez; durum beklemeye geçer ve sıfırlanma saatinde kaldığı parçadan devam eder.

## Başlatma ve kullanım

Proje kök klasöründe aşağıdaki komutu çalıştırın:

```powershell
cargo run --release -p kicklarkcia-web
```

Sunucu yalnızca yerel makinede (`127.0.0.1`) çalışır ve varsayılan olarak `http://127.0.0.1:4950` adresini dinler. Kapatmak için terminalde `Ctrl+C` tuşlarına basın.

Windows'ta komut yazmadan açmak için, bir kez derledikten sonra `scripts/kick-klip.ps1` dosyasına masaüstü kısayolu yapılabilir. Site kapalıysa arka planda başlatır, açıksa yalnızca tarayıcıda gösterir. Bu şekilde açılan sitenin penceresi yoktur; bilgisayar kapanana kadar çalışır.

### Web arayüzü

- **Klipler (`#/klipler`)**: Yayınlara göre gruplanmış 16:9 küçük resim ızgarası, yayın filtresi ve puan / yayın sırası sıralaması. Masaüstünde bir klibin üzerine gelindiğinde (veya klavye odağıyla) sessiz önizleme başlar; tıklayarak düzenleyici açılır.
- **Klip düzenleyici (`#/klip/<id>`)**:
  - 30 sn öncesi ve sonrası payları içeren kaynak video üzerinde çalışır; film şeritli zaman çizgisinde başlangıç/bitiş kolları sürüklenebilir veya **Buradan başlat** (`I`) / **Burada bitir** (`O`) ve ±1 sn / tek kare düğmeleriyle ince ayar yapılabilir.
  - Aralık saklanan payların içindeyse Kick'ten yeniden indirme yapılmaz; kenara dayanıldığında **30 sn daha getir** ile bölüm genişletilebilir. Yalnızca başlık değiştirildiğinde video dosyasına dokunulmaz.
  - **Klibi indir** seçili aralığı (`<kanal>-<tarih>-<başlık>.mp4`), **Paylı indir** ise 30 sn paylı bölümü (`...-payli.mp4`) indirir.
  - Klavye kısayolları: `Boşluk` (oynat/duraklat), `← / →` (1 sn), `Shift + ← / →` (tek kare), `I / O` (başlangıç/bitiş), `N / P` (sonraki/önceki klip), `Esc` (kliplere dön).
  - İsteğe bağlı dikey çıktılar (`larkcia`, `blur`, `split` ve kadraj ayarı) sağ sütundaki **Dikey düzen seçenekleri** altında yer alır.
- **Yayınlar (`#/yayinlar`)**: Yayınların tarihi, süresi, durumu, aktif adım ilerlemesi (İndiriliyor / İzleniyor / Kesiliyor), kota beklemesi ve hatalar. **Şimdi kontrol et**, **Klip çıkar** ve **Tekrar dene** işlemleri buradan yapılır.
- **Ayarlar (`#/ayarlar`)**: Kanal adı, kontrol sıklığı, analiz yöntemi/modeli, otomatik klip süresi ve varsayılan düzen ayarları.

### İsteğe bağlı ortam değişkenleri

- `KICKLARKCIA_PORT`: Dinlenecek yerel port (varsayılan: `4950`)
- `KICKLARKCIA_DATA`: Veri klasörünün yolu (varsayılan: çalışma klasörü altında `data`)

Örnek:

```powershell
$env:KICKLARKCIA_PORT = "5050"
$env:KICKLARKCIA_DATA = "veri"
cargo run --release -p kicklarkcia-web
```

## Dosyalar nerede saklanır?

Varsayılan olarak tüm çalışma verileri `data/` klasörü altında (veya `KICKLARKCIA_DATA` ile belirtilen klasörde) tutulur:

- `data/kicklarkcia.db`: Yayın durumları, analiz sonuçları, klip kayıtları ve ayarlar (SQLite)
- `data/videos/`: İndirilen kaynak yayın videoları (varsayılan 360p; otomatik silinmez)
- `data/sections/`: Klip başına 30 sn paylı 1080p bölümler (`faststart` ile; klip silinince temizlenir)
- `data/clips/`: Kesilen MP4 klipler (varsayılan 16:9 `wide` veya seçilen dikey düzen)
- `data/thumbs/`: 16:9 küçük resimler ve 24 karelik zaman çizgisi film şeritleri (klip silinince temizlenir)
- `data/work/`: Analiz ve bölüm indirme sırasında kullanılan geçici dosyalar (iş bitince temizlenir)

## İnternetten erişim (isteğe bağlı)

Site, `xanaphian.com/larkcia` gibi bir adresten şifreyle açılabilir. Yerel site (`4950`) bundan etkilenmez ve şifre istemez.

1. Veri klasörüne `uzak-erisim.json` dosyasını koyun ve siteyi yeniden başlatın:
   `{ "public_url": "https://ornek.com/larkcia", "port": 4952 }`
2. Yerel sitede **Ayarlar → İnternetten erişim** bölümünden şifreyi yazın. Şifre yokken kimse giremez.
3. `cloudflare/` klasöründeki Worker'ı, Cloudflare Tunnel üzerinden `127.0.0.1:4952` adresine bağlayın. Tünel **yalnızca bu porta** bağlanmalıdır; `4950` şifresizdir.

- Bu porta gelen her istek oturum ister; yalnızca giriş sayfası ve onun dosyaları açıktır.
- Şifrenin argon2id özeti ve yanlış deneme sayıları `uzak-giris.json` dosyasında durur. Oturumlar bellektedir: 7 gün sürer, site yeniden başlayınca ya da şifre değişince biter.
- Aynı adresten 5, toplamda 20 yanlış denemeden sonra giriş durur; bekleme her yanlışta ikiye katlanır (en çok 24 ve 6 saat) ve yeniden başlatınca sıfırlanmaz. Yeni şifre yazmak beklemeyi kaldırır.

## Diski küçük bir sunucuda çalıştırma (isteğe bağlı)

Yayınları sunucu izler ve site orada açık kalır, klipler ise kendi bilgisayarına iner. Bu mod varsayılan olarak kapalıdır.

**Sunucuda** şu ortam değişkenleriyle açılır:

- `KICKLARKCIA_AZ_DISK=1`: Yayın bütün olarak indirilmez. 20 dakikalık 360p parçalar tek tek indirilir, izletilir ve hemen silinir. 1080p video saklanmaz; veritabanı ve küçük resimler kalır. `agy`nin kendi klasöründe her izlemeden kalan kopya (yaklaşık 10 MB) da `agy conversations clean` ile silinir.
- `KICKLARKCIA_GECICI_MB`: Geçici dosyaların toplam sınırı (varsayılan `1024`, en az `500`). Diskte ayrıca 200 MB her zaman boş bırakılır; yer yetmezse parça hiç indirilmez.

Sitede bir klip açıldığında ya da "Klibi indir" denildiğinde video o anda hazırlanır, bir süre sonra silinir. Aynı anda en fazla iki klip hazırlanır.

Ekranı olmayan sunucuda internet şifresi `kicklarkcia sifre` ile belirlenir.

**Kendi bilgisayarında** aynı program alıcı olarak çalışır:

1. Sitede **Ayarlar → Kliplerin bilgisayarına inmesi → Anahtar oluştur** de.
2. Bilgisayarında `kicklarkcia al` komutunu çalıştır; ilk açılışta site adresini, anahtarı ve klasörü sorar.

Alıcı dakikada bir yeni klip olup olmadığına bakar ve 1080p bölümleri doğrudan Kick'ten indirir; video sunucudan geçmez. Bilgisayar kapalıyken çıkan klipler açılınca iner. Sitede kırpılan klibin yeni hali de iner. Üzerinde değişiklik yaptığın bir dosyanın üstüne yazılmaz, yenisi yanına kaydedilir. Kick yayını silmişse bunu söyler ve o klibi bir daha denemez. Anahtar yalnızca klip listesini açar ve Ayarlar'dan iptal edilebilir.

## Güvenlik notları

- Sunucu yalnızca `127.0.0.1` arayüzüne bağlanır; dış ağdan ancak yukarıdaki şifreli port bir tünelle açılırsa erişilir.
- Tüm isteklerde `Host` başlığı (`127.0.0.1:<port>` veya `localhost:<port>`) doğrulanır.
- Durum değiştiren (`POST`, `PUT`, `DELETE`) isteklerde aynı yerel `Origin` başlığı zorunludur.
- Video, küçük resim ve indirme dosya yolları istek parametresinden değil, yalnızca veritabanı kimliğinden türetilir.

## İsteğe bağlı: Gemini API modu (`GEMINI_API_KEY`)

`agy` yerine doğrudan Gemini HTTP API kullanmak isterseniz, Ayarlar sekmesinden **Analiz yöntemi** seçeneğini **Gemini API** olarak değiştirebilir ve `GEMINI_API_KEY` ortam değişkenini tanımlayabilirsiniz.

API anahtarını proje klasörüne, `.env` dosyasına veya koda **yazmayın**. Windows'ta yalnızca kendi kullanıcınız için ortam değişkeni olarak tanımlayabilirsiniz:

**Kalıcı olarak kullanıcı ortam değişkenine eklemek için (PowerShell):**

```powershell
[Environment]::SetEnvironmentVariable("GEMINI_API_KEY", "BURAYA_ANAHTARINIZ", "User")
```

**Yalnızca açık olan PowerShell oturumu için:**

```powershell
$env:GEMINI_API_KEY = "BURAYA_ANAHTARINIZ"
```

Anahtar yalnızca bellekten okunur; veritabanına, loglara veya web yanıtlarına yazılmaz.

## Yazı tipi lisansı

Web arayüzünde ve `larkcia` düzenindeki klip başlıklarında gömülü **Rubik** değişken yazı tipi (`crates/core/assets/rubik/Rubik-wght.ttf`, The Rubik Project Authors) kullanılmaktadır. Bu yazı tipi **SIL Open Font License 1.1 (OFL)** altında lisanslanmıştır; tam lisans metni `crates/core/assets/rubik/OFL.txt` dosyasında yer alır.

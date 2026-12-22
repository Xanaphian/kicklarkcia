# kicklarkcia

`kicklarkcia`, bir Kick kanalındaki (varsayılan `kick.com/larkcia`) yayın bittiğinde kaydı indirir, bilgisayarda oturumu açık Antigravity CLI (`agy`) ile analiz ederek öne çıkan sohbet, tepki ve komik anları bulur, 1080x1920 dikey MP4 kliplere böler ve yerel web arayüzünde sunar.

Varsayılan modda **API anahtarı gerekmez**. Kaydın tamamı analiz için yalnızca 360p indirilir; 1080p yalnızca seçilen kliplerin kesildiği kısa aralıklar için indirilir (istenirse Ayarlar'dan "Tüm yayını 1080p indir" açılabilir).

Klipler hiçbir platformda kendiliğinden paylaşılmaz; inceleme, başlangıç/bitiş düzeltme, kadraj ayarı (`focus_x`), düzen değiştirme (`larkcia`, `blur` veya `split`), indirme ve silme işlemleri tamamen yerel web arayüzünden yapılır.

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

Oturum açık olduğu sürece `kicklarkcia` 20 dakikalık düşük boyutlu parçaları `agy` ile izletir. Kota dolduğunda iş hata vermez; durum `Analiz ediliyor (Kota bekleniyor)` olarak bekler ve sıfırlanma saatinde kaldığı parçadan devam eder.

## Başlatma

Proje kök klasöründe aşağıdaki komutu çalıştırın:

```powershell
cargo run --release -p kicklarkcia-web
```

Sunucu yalnızca yerel makinede (`127.0.0.1`) çalışır ve varsayılan olarak `http://127.0.0.1:4950` adresini dinler. Tarayıcıdan bu adresi açarak **Klipler**, **Yayınlar** ve **Ayarlar** sekmelerini kullanabilirsiniz. Kapatmak için terminalde `Ctrl+C` tuşlarına basın.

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
- `data/sections/`: Klip kesimi ve yeniden kesim için indirilen 1080p klip bölümleri (klip silinince temizlenir)
- `data/clips/`: Kesilen 1080x1920 dikey MP4 klipler
- `data/work/`: Analiz sırasında kullanılan geçici parçalar (iş bitince temizlenir)

## Güvenlik notları

- Sunucu yalnızca `127.0.0.1` arayüzüne bağlanır; dış ağdan erişilmez.
- Tüm isteklerde `Host` başlığı (`127.0.0.1:<port>` veya `localhost:<port>`) doğrulanır.
- Durum değiştiren (`POST`, `PUT`, `DELETE`) isteklerde aynı yerel `Origin` başlığı zorunludur.
- Video ve indirme dosya yolları istek parametresinden değil, yalnızca veritabanı kimliğinden türetilir.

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

`larkcia` düzenindeki klip başlıkları için gömülü **Rubik** değişken yazı tipi (`crates/core/assets/rubik/Rubik-wght.ttf`, The Rubik Project Authors) kullanılmaktadır. Bu yazı tipi **SIL Open Font License 1.1 (OFL)** altında lisanslanmıştır; tam lisans metni `crates/core/assets/rubik/OFL.txt` dosyasında yer alır.

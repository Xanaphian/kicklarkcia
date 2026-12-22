# kicklarkcia

`kicklarkcia`, bir Kick kanalındaki (varsayılan `kick.com/larkcia`) yayın bittiğinde kaydı indirir, Gemini ile analiz ederek öne çıkan sohbet, tepki ve komik anları bulur, 1080x1920 dikey MP4 kliplere böler ve yerel web arayüzünde sunar.

Klipler hiçbir platformda kendiliğinden paylaşılmaz; inceleme, başlangıç/bitiş düzeltme, düzen değiştirme (`blur` veya `split`), indirme ve silme işlemleri tamamen yerel web arayüzünden yapılır.

## Gereksinimler

- **Rust** araç takımı (`cargo`, `rustc`, edition 2021)
- **yt-dlp** (`curl-cffi` desteğiyle birlikte, `PATH` içinde)
- **ffmpeg** ve **ffprobe** (`PATH` içinde)
- **Gemini API anahtarı** (`GEMINI_API_KEY` ortam değişkeni)

Eksik bir araç veya eksik `GEMINI_API_KEY` durumunda sunucu yine de açılır ve eksikler arayüzün üst kısmında uyarı olarak gösterilir.

## Windows'ta `GEMINI_API_KEY` ayarlama (dosyaya yazmadan)

API anahtarını proje klasörüne, `.env` dosyasına veya koda **yazmayın**. Windows'ta yalnızca kendi kullanıcınız için ortam değişkeni olarak tanımlayabilirsiniz:

**Kalıcı olarak kullanıcı ortam değişkenine eklemek için (PowerShell):**

```powershell
[Environment]::SetEnvironmentVariable("GEMINI_API_KEY", "BURAYA_ANAHTARINIZ", "User")
```

Bu komuttan sonra yeni bir terminal açtığınızda `GEMINI_API_KEY` otomatik olarak kullanılabilir olur.

**Yalnızca açık olan PowerShell oturumu için ayarlamak isterseniz:**

```powershell
$env:GEMINI_API_KEY = "BURAYA_ANAHTARINIZ"
```

Anahtar yalnızca bellekten okunur; veritabanına, loglara veya web yanıtlarına yazılmaz.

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
- `data/videos/`: İndirilen kaynak yayın videoları (otomatik silinmez)
- `data/clips/`: Kesilen 1080x1920 dikey MP4 klipler
- `data/work/`: Analiz sırasında kullanılan geçici 360p kopyalar ve parçalar (iş bitince temizlenir)

## Güvenlik notları

- Sunucu yalnızca `127.0.0.1` arayüzüne bağlanır; dış ağdan erişilmez.
- Tüm isteklerde `Host` başlığı (`127.0.0.1:<port>` veya `localhost:<port>`) doğrulanır.
- Durum değiştiren (`POST`, `PUT`, `DELETE`) isteklerde aynı yerel `Origin` başlığı zorunludur.
- Video ve indirme dosya yolları istek parametresinden değil, yalnızca veritabanı kimliğinden türetilir.

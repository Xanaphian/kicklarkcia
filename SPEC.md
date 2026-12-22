# kicklarkcia: Kick yayınından otomatik klip

`kick.com/larkcia` yayını bitince kaydı indirir, Gemini'ye izletir, iyi anları
dikey kliplere böler ve yerel bir web sitesinde gösterir. Önce site; masaüstü
uygulaması sonraki aşama, bu yüzden iş mantığı web katmanından ayrı durur.

## Yapı (Rust workspace)

- `crates/core`: iş hattı, veritabanı, dış araç çağrıları. Web'den habersiz.
- `crates/web`: axum sunucusu ve arayüz. Tek binary, statik dosyalar içine gömülü.
- Kayıt: SQLite. Dış araçlar: `yt-dlp` (`curl-cffi` ile) ve `ffmpeg`/`ffprobe`.
- Windows'ta çalışmalı. Dış komutlar argüman listesiyle çağrılır, shell kullanılmaz.

## İş hattı

Durumlar: `found → downloading → analyzing → cutting → done`, hata olursa `failed`.
Durum veritabanındadır; program yeniden açılınca kaldığı adımdan sürer. Aynı anda
tek yayın işlenir.

1. **Algılama.** Birkaç dakikada bir `yt-dlp --flat-playlist -J <kanal>/videos`.
   Yayın sürerken de kayıt listede görünebilir: `is_live` olanı atla, bitince al.
   İlk açılışta eski kayıtlar listelenir ama kendiliğinden işlenmez; elle "Klip çıkar"
   denebilir. Ağ hatası "yayın bitti" sayılmaz.
   Yayın kopunca birkaç dakikalık ayrı kayıtlar oluşuyor: 5 dakikadan kısa kaydı
   kendiliğinden işleme. Son kayıtlar 1,5-7 saat ve "Just Chatting" kategorisinde;
   seçimde sohbet, tepki ve komik anlar öne alınır.
2. **İndirme.** En fazla 1080p, `.part` ile devam edebilir. Önce boş disk kontrolü.
   Abonelere özel kayıtta açık hata mesajı ver. Kaynak video kendiliğinden silinmez.
3. **Analiz.** 360p kopya üret, 45 dakikalık, 1 dakika örtüşen parçalara böl. Her
   parçayı Files API'ye yükle, `ACTIVE` olmasını bekle, `generateContent` ile
   yapılandırılmış JSON iste: `start`, `end`, `title`, `reason`, `score` (0-100).
   - Model ayardan gelir, varsayılan `gemini-3.8-flash`, düşük medya çözünürlüğü.
   - Zamanlar parça içi `MM:SS` gelir (60 dakikayı geçmez); parça başlangıcı eklenir.
   - Doğrula: `start < end`, video sınırları içinde, 15-90 sn. Örtüşen adayları
     puana göre tekilleştir. Uygun an yoksa sıfır klip geçerli sonuçtur.
   - 429 ve 5xx için artan beklemeyle sınırlı tekrar. Yüklenen dosyayı iş bitince sil.
4. **Kesme.** Orijinal kaliteden yeniden kodlayarak 1080x1920 H.264/AAC MP4.
   Düzenler: `blur` (ortada yayın, arkada bulanık) ve `split` (üstte kamera, altta
   oyun; kamera dikdörtgeni ayarlardan). Düzen, klip bazında değiştirilip yeniden
   kesilebilir.

## Site

Türkçe, koyu tema, telefonda da düzgün.

- Yayınlar: durum, ilerleme, hata, "Klip çıkar" / "Tekrar dene".
- Klipler: dikey oynatıcı, başlık, seçilme nedeni, puan; başlangıç/bitiş düzeltme,
  yeniden kesme, indirme, silme (onaylı).
- Ayarlar: kanal, kontrol sıklığı, model, klip süresi, düzen, kamera alanı.

## Kurallar

- `GEMINI_API_KEY` yalnızca ortam değişkeninden okunur; loga, arayüze, repoya girmez.
  Repo herkese açık: `.env`, `data/` ve videolar `.gitignore`'da.
- Sunucu yalnızca `127.0.0.1` dinler; durum değiştiren istekte `Origin` denetlenir.
- Dosya yolları veritabanı kimliğinden türetilir, istekten alınmaz.
- Klipler hiçbir yerde kendiliğinden paylaşılmaz.

## Açık konular

- Altyazı, yazı tipi, kamera yerleşimi: Instagram'daki örnek klipler görülünce eklenecek.
- Gemini'ye Antigravity CLI (`agy`) üzerinden video verilebiliyor mu? Belgede yalnızca
  metin girişi anlatılıyor. Doğrulanana kadar Gemini API kullanılır.

## Bitti sayılması için

- `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` temiz.
- Testler: canlı kayıt atlama, zaman çevirme, tekilleştirme, kaldığı yerden sürme,
  sahte Gemini sunucusu ve ffmpeg ile üretilmiş kısa videoyla uçtan uca akış.
- Gerçek kanalın kayıt listesi okunabiliyor ve kısa bir bölüm indirilebiliyor.

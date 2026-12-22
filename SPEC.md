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
2. **İndirme.** Önce kaydın tamamı yalnızca 360p iner (`-N 8`, `.part` ile devam eder);
   analiz bundan yapılır. 1080p yalnızca seçilen klip aralıkları için, kesme adımında iner.
   Önce boş disk kontrolü. Abonelere özel kayıtta açık hata mesajı ver. İndirilen kaynak
   kendiliğinden silinmez. Ayarda "tüm yayını 1080p indir" seçeneği vardır, varsayılan kapalı.
3. **Analiz.** API anahtarı gerekmez: bilgisayarda oturumu açık Antigravity CLI (`agy`)
   kullanılır. Analiz bir trait arkasındadır; Gemini API isteğe bağlı ikinci seçenek olarak
   kalır, varsayılan kapalıdır.
   - 360p kopya 20 dakikalık, 1 dakika örtüşen parçalara bölünür: 1 fps, 16 kHz mono ses, en çok 14 MB.
   - `agy` videoyu `read_file` ile açar. Seçenek verilmezse yalnızca ilk 60 saniyeyi görür ve yine de
     başarılı döner; bir okuma en çok 600 karedir. Bu yüzden tam aralık ve 0,5 FPS açıkça istenir
     ve dosya tek kez açılır (denendi: 20 dakika, yaklaşık 85 saniye).
   - Her parça kendi boş klasöründe `agy -p --mode plan --output-format stream-json --json-schema`
     ile izletilir. Aynı anda tek `agy` çalışır, aralarda beklenir.
     `--dangerously-skip-permissions` kullanılmaz, genel ayarlar ve oturum bilgisi okunmaz.
   - Olay akışındaki `read_file` çağrısından tüm aralığın açıldığı doğrulanır. Video okunamadıysa bu "klip yok"
     sayılmaz, hatadır. Sıfır klip yalnızca video izlendiyse geçerli sonuçtur.
   - Oturum kapalıysa açık mesajla durur. Kota dolunca iş hata almaz: bekler ve sonra
     kaldığı parçadan sürer. Biten parça yeniden izletilmez.
   - Zamanlar parça içi `MM:SS` gelir; parça başlangıcı eklenir. Doğrula: `start < end`,
     video sınırları içinde, 15-90 sn. Örtüşen adayları puana göre tekilleştir.
4. **Kesme.** Her klip aralığı birkaç saniye payla `--download-sections` ile en fazla 1080p
   indirilir, sonra tam yerinden 1080x1920 H.264/AAC MP4 olarak kesilir. Başlangıç/bitiş
   değişince eksik aralık yeniden indirilir. Kayıt Kick'ten kalkmışsa açık hata verilir.
   Varsayılan düzen `larkcia`: 1080x1920 siyah zemin; yayıncının yüzünü ortalayan yakın
   kırpma 1080x1310 olarak y=336'dan başlar (`focus_x` klip başına düzeltilebilir);
   üstünde Rubik kalın, beyaz, küçük harfli, 2-5 kelimelik başlık; altyazı yok.
   Diğer düzenler: `blur` (ortada yayın, arkada bulanık) ve `split` (üstte kamera, altta
   oyun; kamera dikdörtgeni ayarlardan). Düzen, klip bazında değiştirilip yeniden
   kesilebilir.

## Site

Türkçe, koyu tema, telefonda da düzgün.

- Yayınlar: durum, ilerleme, hata, "Klip çıkar" / "Tekrar dene".
- Klipler: dikey oynatıcı, başlık, seçilme nedeni, puan; başlangıç/bitiş düzeltme,
  yeniden kesme, indirme, silme (onaylı).
- Ayarlar: kanal, kontrol sıklığı, model, klip süresi, düzen, kamera alanı.

## Kurallar

- `GEMINI_API_KEY` isteğe bağlıdır ve yalnızca ortam değişkeninden okunur; loga, arayüze, repoya girmez.
  Repo herkese açık: `.env`, `data/` ve videolar `.gitignore`'da.
- Sunucu yalnızca `127.0.0.1` dinler; durum değiştiren istekte `Origin` denetlenir.
- Dosya yolları veritabanı kimliğinden türetilir, istekten alınmaz.
- Klipler hiçbir yerde kendiliğinden paylaşılmaz.

## Açık konular

- Altyazı: incelenen iki Reels örneğinde yok, istenirse eklenecek.

## Bitti sayılması için

- `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` temiz.
- Testler: canlı kayıt atlama, zaman çevirme, tekilleştirme, kaldığı yerden sürme,
  sahte `agy`, kota dolması, sahte Gemini sunucusu ve ffmpeg ile üretilmiş kısa videoyla uçtan uca akış.
- Gerçek kanalın kayıt listesi okunabiliyor ve kısa bir bölüm indirilebiliyor.

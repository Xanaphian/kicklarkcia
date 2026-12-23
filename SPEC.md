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
4. **Kesme.** Klipler yayıncının kendisi tarafından dikey yapılır; bu yüzden varsayılan
   düzen `wide`: orijinal 16:9 görüntü, en fazla 1080p, kırpma, bulanıklık ve yazı yok.
   - Klip başına tek kaynak aralık indirilir ve saklanır: başlangıç - 30 sn ile bitiş + 30 sn
     (kaydın sınırlarında kısalır). Aynı anda en fazla 3 indirme.
   - Otomatik klip yeniden kodlanmadan kopyalanır (`-c copy`), başlangıç en yakın önceki
     anahtar kareye çekilir (Kick'te 2 sn'de bir) ve gerçek başlangıç kaydedilir.
   - Ses ve görüntü dosyanın sıfırıncı saniyesinde birlikte başlar. Baştaki fazlalık MP4 düzenleme
     listesiyle (edit list) gizlenmez: bazı programlar bu listeyi okumaz ve ses kayar. Bunun için
     bölüm 4 sn erken indirilir, anahtar kareden kesilir. `tests/av_sync.rs` bunu denetler.
   - Kullanıcı başlangıç/bitişi değiştirince tam yerinden kesilir (x264). Aralık payın
     içindeyse Kick'ten yeniden indirilmez.
   - İki indirme: "Klibi indir" (seçili aralık) ve "Paylı indir" (30 sn paylarla).
   - Kayıt Kick'ten kalkmışsa açık hata verilir. Eski klipler açılmaya devam eder.
   - İsteğe bağlı düzenler: `larkcia` (siyah zeminli dikey, Rubik başlık), `blur`, `split`.

## Az disk modu ve alıcı

- `pipeline/low_disk.rs`: `CoreConfig::low_disk` doluysa `step_download` atlanır; her analiz parçası kendi 360p aralığıyla indirilir ve silinir, `step_cut` yerine klipler yalnızca listelenir. İstek üzerine yapılan videolar `cache/` altındadır; toplam sınırı `make_room` tutar.
- `receiver.rs` (core): `kicklarkcia al`. Listeyi `GET /api/receiver/clips` ile alır, indirilenleri `alici-durum.json` dosyasında tutar. `Clip::revision` videoyu değiştiren her düzenlemede artar.
- `receiver.rs` (web): anahtarın yalnızca özeti `alici-anahtar.json` dosyasında saklanır; anahtar bu tek adres dışında hiçbir şeyi açmaz.

## Site

Türkçe, koyu tema, telefonda da düzgün.

- Yayınlar: durum, ilerleme, hata, "Klip çıkar" / "Tekrar dene".
- Klipler: gerçek 16:9 küçük resimlerden ızgara, süre ve puan, üzerine gelince sessiz önizleme.
- Klip düzenleyici: büyük oynatıcı, film şeritli zaman çizgisi, paylar soluk, klip aralığı
  belirgin, sürüklenen uçlar, "Buradan başlat" / "Burada bitir", klavye, önceki/sonraki klip.
- Ayarlar: kanal, kontrol sıklığı, model, klip süresi, düzen, kamera alanı.

## Kurallar

- `GEMINI_API_KEY` isteğe bağlıdır ve yalnızca ortam değişkeninden okunur; loga, arayüze, repoya girmez.
  Repo herkese açık: `.env`, `data/` ve videolar `.gitignore`'da.
- Sunucu yalnızca `127.0.0.1` dinler; durum değiştiren istekte `Origin` denetlenir.
- İnternetten erişim ayrı bir yerel porttadır (`uzak-erisim.json`): her istek oturum ister, `Host`/`Origin` ayarlanan adresle birebir eşleşir, şifre yalnızca yerel siteden değiştirilir.
- Dosya yolları veritabanı kimliğinden türetilir, istekten alınmaz.
- Klipler hiçbir yerde kendiliğinden paylaşılmaz.

## Açık konular

- Altyazı: incelenen iki Reels örneğinde yok, istenirse eklenecek.

## Bitti sayılması için

- `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` temiz.
- Testler: canlı kayıt atlama, zaman çevirme, tekilleştirme, kaldığı yerden sürme,
  sahte `agy`, kota dolması, sahte Gemini sunucusu ve ffmpeg ile üretilmiş kısa videoyla uçtan uca akış.
- Gerçek kanalın kayıt listesi okunabiliyor ve kısa bir bölüm indirilebiliyor.

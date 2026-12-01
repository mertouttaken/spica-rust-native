# Purpur ve Rust proxy A/B karşılaştırması

Üç kol aynı Purpur 1.21.4 derlemesini, `world-heavy-v24-snapshot` dünya kopyasını ve aynı 20 botu kullanır. Her kol için üç boyut yeniden kopyalanır. Botlar spectator olarak yoğun farmın merkezine yerleştirilir. Ölçüm probu, tick sürelerini ve oyuncu sayısını kaydeder.

| Kol | Oyuncu tarafındaki AES/CFB8 ve zlib | Purpur bağlantısı | Birleştirme |
|---|---|---|---|
| Doğrudan Purpur | Purpur | Oyuncu doğrudan JVM’ye bağlanır | Kapalı |
| Rust proxy | Rust | Modern forwarding ile şifresiz, sıkıştırmasız localhost bağlantısı | Kapalı |
| Rust proxy ve birleştirme | Rust | Aynı localhost bağlantısı | 100 ms |

Oyuncu tarafındaki sıkıştırma eşiği tüm kollarda 256 bayttır. Üç kol da gerçek AES/CFB8 paket akışını kullanır. İzole test profilleri, doğrudan bağlanan JVM’ye localhost’taki test `hasJoined` uç noktası, Rust’a ise yalnız test ikilisinde bulunan profil tablosu üzerinden sağlanır. UUID’ler iki tarafta aynıdır. Böylece şifreleme, sıkıştırma, imzalı modern forwarding ve Play paket akışı ölçülür. Mojang’ın dış ağdaki oturum servisi ile giriş gecikmesi bu deneyin kapsamı dışındadır.

Windows’ta JVM ve proxy aynı altı mantıksal işlemciyi paylaşır (`0x3f`). Botlar diğer iki işlemciye sabitlenir (`0xc0`). Java 21, G1GC ve 2 GiB heap tüm kollarda aynıdır. Her turda üç kolun sırası dönüşür. Pencereler, iki işlemci kümesindeki kalan CPU yükü de en fazla 5 yüzde puan ayrıştığında ve trafik sayacının ölçüm sınırına farkı 100 ms içinde kaldığında üçlü olarak eşleşir. Kalan yük, ölçülen süreçler çıkarıldıktan sonra işletim sistemi ağ işini ve arka plan süreçlerini de içerir. Eşleştirme önce aynı tura, sonra birbirine en yakın turlara bakar. Her pencere en fazla bir kez kullanılır.

JVM ve Rust CPU süreleri ayrı süreç sayaçlarından gelir ve 20 saniye duvar süresine ölçeklenir. MSPT ve p99 hesabına CPU ölçüm aralığında biten `ServerTickEndEvent` örnekleri girer. Trafik, 20 botun aldığı Minecraft Play çerçevelerini ve çerçeve başlıkları dahil baytları kapsar. Windows’ta kullanılan vendored OpenSSL, bu derlemede `OPENSSL_NO_ASM` ile derlenmiştir. Test loopback TCP üzerinde çalışır.

## İlk ölçüm (`31624a2`)

Purpur `1.21.4-2416-HEAD@51aafbc` üzerinde üç tur çalıştı. Her kolda 20 saniye ısınmanın ardından üç adet 12 saniyelik pencere alındı. Dokuz koşunun tamamında 20 bot hazır kaldı ve erken bağlantı kaybı görülmedi. Kaynak dünya dosyalarının SHA-256 değerleri koşu öncesi ve sonrasında eşleşti.

### Yükü eşleşen pencereler

Kol başına dokuz pencereden ikisi eşleşti. Bir üçlü aynı turdan, ikincisi komşu turlardan geldi. Sunucu ve bot işlemci kümelerinde gözlenen en büyük kalan yük farkları sırasıyla 2,85 ve 4,27 yüzde puandı. Yüzdeler doğrudan Purpur’a göre hesaplanmıştır.

| Metrik | Doğrudan Purpur | Rust proxy | Rust proxy ve birleştirme |
|---|---:|---:|---:|
| Tick örneği | 486 | 482 | 504 |
| MSPT | 33,02 ms | 35,83 ms (+%8,5) | 37,26 ms (+%12,9) |
| Tick p99 | 48,96 ms | 77,59 ms (+%58,5) | 64,45 ms (+%31,6) |
| JVM CPU, CPU-sn / 20 sn | 77,84 | 54,48 (−%30,0) | 51,63 (−%33,7) |
| Rust CPU, CPU-sn / 20 sn | 0 | 21,10 | 24,47 |
| JVM + Rust CPU, CPU-sn / 20 sn | 77,84 | 75,58 (−%2,9) | 76,09 (−%2,2) |
| Play paketi/sn | 326.804 | 321.780 (−%1,5) | 318.015 (−%2,7) |
| Varlık paketi/sn | 319.112 | 314.088 (−%1,6) | 310.261 (−%2,8) |
| İstemciye trafik, KiB/sn | 3.617,1 | 3.566,2 (−%1,4) | 3.535,1 (−%2,3) |

### Tüm pencereler

Arka plan yükü eşleşmeyen örnekler de dahil edildiğinde aşağıdaki değerler gözlendi. Bu dağılım, sonuçların pencere seçimine duyarlılığını gösterir.

| Metrik | Doğrudan Purpur | Rust proxy | Rust proxy ve birleştirme |
|---|---:|---:|---:|
| Tick örneği | 2.160 | 2.170 | 2.190 |
| MSPT | 28,72 ms | 33,21 ms (+%15,6) | 29,28 ms (+%1,9) |
| Tick p99 | 55,28 ms | 69,37 ms (+%25,5) | 61,71 ms (+%11,6) |
| JVM CPU, CPU-sn / 20 sn | 66,24 | 48,90 (−%26,2) | 46,30 (−%30,1) |
| Rust CPU, CPU-sn / 20 sn | 0 | 19,91 | 22,20 |
| JVM + Rust CPU, CPU-sn / 20 sn | 66,24 | 68,81 (+%3,9) | 68,50 (+%3,4) |
| Play paketi/sn | 321.418 | 318.621 (−%0,9) | 314.764 (−%2,1) |
| Varlık paketi/sn | 313.729 | 311.004 (−%0,9) | 307.156 (−%2,1) |
| İstemciye trafik, KiB/sn | 3.564,3 | 3.529,5 (−%1,0) | 3.493,9 (−%2,0) |

Proxy, JVM CPU zamanının önemli bir kısmını Rust sürecine taşıdı. Toplam süreç CPU’sundaki fark pencere seçimine göre yön değiştirdi. Her iki örnek grubu da proxy kollarında daha yüksek MSPT ve p99 gösterdi. Birleştirme açık kolda ölçülen dokuz pencerenin tamamında **0 birleşme** kaydedildi. Eski algoritma yalnızca aynı varlığa ait uyumlu, ardışık ve bundle dışında gelen hareket paketlerini birleştiriyordu. Bu deneydeki trafik farkı paket birleştirmeye atfedilemez.

## Sıfır birleşmenin teşhisi

Eski tek yuvalı birleştiriciyle 20 botlu bir teşhis koşusu yapıldı. Soket `flush()` çağrısı yalnız yazıcı kuyruğunu boşaltıyordu. Son tarih dolmadan gönderimin nedeni tek bekleme yuvasıydı. Farklı bir varlığın hareketi veya uyumsuz bir paket gelir gelmez bekleyen hareket yazıcıya devrediliyordu. Harekete ait 100 ms son tarih yalnız araya başka paket girmediğinde işe yarıyordu.

Purpur 2416’nın `GameProtocols` sırası ve canlı Play akışı aynı ID’leri gösterdi. Aşağıdaki dağılım, teşhis koşusundaki 20 bot için Purpur’dan proxy’ye gelen paketleri girişten kapanışa kadar sayar. `0x00` açılış ve kapanış işaretleri ayrı sütunlardadır. Teşhis loglaması performans karşılaştırmasında kapalı tutulur.

| Protocol 769 clientbound Play paketi | ID | Bundle dışında / açan | Bundle içinde / kapatan |
|---|---|---:|---:|
| Bundle Delimiter | `0x00` | 21.904 | 21.904 |
| Entity Event | `0x1F` | 20 | 0 |
| Entity Position Sync | `0x20` | 127.067 | 0 |
| Move Entity Pos | `0x2F` | 2.517.896 | 0 |
| Move Entity PosRot | `0x30` | 887.071 | 0 |
| Move Entity Rot | `0x32` | 39.096 | 0 |
| Rotate Head | `0x4D` | 1.395.287 | 0 |
| Set Entity Motion | `0x5F` | 4.700.151 | 4.548 |
| Sound | `0x6F` | 214.410 | 0 |
| Teleport Entity | `0x77` | 0 | 0 |

Yeni pencere gövde hareketi ve baş dönüşünü varlık başına ayrı tutar. Süre ilk bekleyen hareketle başlar ve birleşme sırasında uzamaz. Position Sync, Teleport ve metadata öncesi ilgili varlığın hareketi iletilir. Velocity gövde sırasını korur ve bağımsız baş dönüşünü bekletebilir. Bundle sınırları, konfigürasyon geçişleri ve kapsamı bilinmeyen paketler tüm pencereyi kapatır. Bundle içeriği sırayla iletilir. Bekleme alanı bağlantı başına 4.096 yuva ile sınırlıdır.

Düzeltilmiş proxy ile yapılan 20 botlu ön kontrolde üç ölçüm penceresinde sırasıyla 136.869, 163.381 ve 135.893 paket birleştirildi. Toplam 436.143 birleşme ve sıfır bağlantı kaybı görüldü. Ardından üç kollu A/B başlatıldı.

## Düzeltme sonrası A/B

Üç tur aynı dünya dosyaları, 20 bot, CPU yerleşimi, 20 saniye ısınma ve 12 saniyelik ölçüm pencereleriyle tekrarlandı. Dünya hash’leri `31624a2` koşusuyla eşleşti. Dokuz koşunun tamamında 20 bot hazır kaldı ve erken bağlantı kaybı görülmedi. Birleştirme açık kolda tur başına 613.731, 642.970 ve 558.361 birleşme kaydedildi.

### Yükü eşleşen pencereler

İki üçlü kendi turu içinde eşleşti. En büyük kalan yük farkı sunucu işlemcilerinde 3,48, bot işlemcilerinde 3,26 yüzde puandı. Yüzdeler doğrudan Purpur’a göre hesaplanmıştır.

| Metrik | Doğrudan Purpur | Rust proxy | Rust proxy ve birleştirme |
|---|---:|---:|---:|
| Tick örneği | 480 | 481 | 483 |
| MSPT | 23,05 ms | 20,34 ms (−%11,7) | 23,90 ms (+%3,7) |
| Tick p99 | 40,27 ms | 38,00 ms (−%5,6) | 55,28 ms (+%37,3) |
| JVM CPU, CPU-sn / 20 sn | 55,39 | 36,55 (−%34,0) | 39,46 (−%28,8) |
| Rust CPU, CPU-sn / 20 sn | 0 | 16,82 | 19,28 |
| JVM + Rust CPU, CPU-sn / 20 sn | 55,39 | 53,37 (−%3,6) | 58,74 (+%6,0) |
| Play paketi/sn | 322.248 | 308.760 (−%4,2) | 309.711 (−%3,9) |
| İstemciye trafik, KiB/sn | 3.574,6 | 3.419,1 (−%4,3) | 3.533,1 (−%1,2) |
| Birleştirilen paket | 0 | 0 | 408.478 |

### Tüm pencereler

| Metrik | Doğrudan Purpur | Rust proxy | Rust proxy ve birleştirme |
|---|---:|---:|---:|
| Tick örneği | 2.161 | 2.176 | 2.170 |
| MSPT | 20,91 ms | 23,63 ms (+%13,0) | 18,86 ms (−%9,8) |
| Tick p99 | 38,50 ms | 52,50 ms (+%36,4) | 46,58 ms (+%21,0) |
| JVM CPU, CPU-sn / 20 sn | 51,71 | 41,14 (−%20,4) | 34,94 (−%32,4) |
| Rust CPU, CPU-sn / 20 sn | 0 | 17,94 | 17,45 |
| JVM + Rust CPU, CPU-sn / 20 sn | 51,71 | 59,09 (+%14,3) | 52,40 (+%1,3) |
| Play paketi/sn | 327.639 | 316.421 (−%3,4) | 305.913 (−%6,6) |
| İstemciye trafik, KiB/sn | 3.632,5 | 3.513,4 (−%3,3) | 3.485,3 (−%4,1) |
| Birleştirilen paket | 0 | 0 | 1.815.062 |

Birleştirme açık kol, standart proxy’ye göre yükü eşleşen iki üçlüde p99’u %45,5, toplam CPU’yu %10,1 ve trafiği %3,3 artırdı. Eşleşmeyen pencereler de dahil edildiğinde aynı kıyasta p99 %11,3, toplam CPU %11,3 ve trafik %0,8 düştü. Birleşme gözlemi üç turun tamamında tekrarlandı. A/B’deki CPU, p99 ve trafik farklarının yönü pencere seçimine duyarlıydı.

## Yeniden çalıştırma

Maven ile eklentiyi `clean package` komutuyla derle. `cargo test -p spica-launcher --release --no-run` çıktısındaki launcher test ikilisini kullan. Botu `cargo build -p spica-bot-bench --features fixture-encryption --release` ile derle. Sonra Windows’ta mevcut Purpur fixture ile çalıştır.

```powershell
python -B benchmarks/proxy_transport.py --seed .test-server --output $output --java (Get-Command java).Source --bots target/release/spica-bot-bench.exe --proxy-test $proxyTest --server-mask 0x3f --bot-mask 0xc0 --rounds 3 --seconds 12 --warmup 20 --require-merges
```

`$proxyTest` launcher test ikilisinin, `$output` yeni sonuç dizininin yoludur. `results.json` her pencerenin tick örneklerini, CPU ve trafik sayaçlarını, eşleşen üçlüleri ve özetleri içerir.

Tek kollu bir kontrol için yeni bir sonuç diziniyle `--coalescing-only --trace-play --require-merges` kullan. Test ikilisi paket ID dağılımını `proxy.log` dosyasına, koşucu ise özetini kolun `result.json` dosyasına yazar.

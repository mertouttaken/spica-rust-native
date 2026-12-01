# Purpur ve Rust proxy A/B karşılaştırması

Üç kol aynı Purpur 1.21.4 derlemesini, `world-heavy-v24-snapshot` dünya kopyasını ve aynı 20 botu kullanır. Her kol için üç boyut yeniden kopyalanır. Botlar spectator olarak yoğun farmın merkezine yerleştirilir. Ölçüm probu, tick sürelerini ve oyuncu sayısını kaydeder.

| Kol | Oyuncu tarafındaki AES/CFB8 ve zlib | Purpur bağlantısı | Birleştirme |
|---|---|---|---|
| Doğrudan Purpur | Purpur | Oyuncu doğrudan JVM’ye bağlanır | Kapalı |
| Rust proxy | Rust | Modern forwarding ile şifresiz, sıkıştırmasız localhost bağlantısı | Kapalı |
| Rust proxy ve birleştirme | Rust | Aynı localhost bağlantısı | 100 ms, uyumlu ardışık hareket paketleri |

Oyuncu tarafındaki sıkıştırma eşiği tüm kollarda 256 bayttır. Üç kol da gerçek AES/CFB8 paket akışını kullanır. İzole test profilleri, doğrudan bağlanan JVM’ye localhost’taki test `hasJoined` uç noktası, Rust’a ise yalnız test ikilisinde bulunan profil tablosu üzerinden sağlanır. UUID’ler iki tarafta aynıdır. Böylece şifreleme, sıkıştırma, imzalı modern forwarding ve Play paket akışı ölçülür. Mojang’ın dış ağdaki oturum servisi ile giriş gecikmesi bu deneyin kapsamı dışındadır.

Windows’ta JVM ve proxy aynı altı mantıksal işlemciyi paylaşır (`0x3f`). Botlar diğer iki işlemciye sabitlenir (`0xc0`). Java 21, G1GC ve 2 GiB heap tüm kollarda aynıdır. Her turda üç kolun sırası dönüşür. Pencereler, iki işlemci kümesindeki kalan CPU yükü de en fazla 5 yüzde puan ayrıştığında ve trafik sayacının ölçüm sınırına farkı 100 ms içinde kaldığında üçlü olarak eşleşir. Kalan yük, ölçülen süreçler çıkarıldıktan sonra işletim sistemi ağ işini ve arka plan süreçlerini de içerir. Eşleştirme önce aynı tura, sonra birbirine en yakın turlara bakar. Her pencere en fazla bir kez kullanılır.

JVM ve Rust CPU süreleri ayrı süreç sayaçlarından gelir ve 20 saniye duvar süresine ölçeklenir. MSPT ve p99 hesabına CPU ölçüm aralığında biten `ServerTickEndEvent` örnekleri girer. Trafik, 20 botun aldığı Minecraft Play çerçevelerini ve çerçeve başlıkları dahil baytları kapsar. Windows’ta kullanılan vendored OpenSSL, bu derlemede `OPENSSL_NO_ASM` ile derlenmiştir. Test loopback TCP üzerinde çalışır.

## Sonuçlar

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

Proxy, JVM CPU zamanının önemli bir kısmını Rust sürecine taşıdı. Toplam süreç CPU’sundaki fark pencere seçimine göre yön değiştirdi. Her iki örnek grubu da proxy kollarında daha yüksek MSPT ve p99 gösterdi. Birleştirme açık kolda ölçülen dokuz pencerenin tamamında **0 birleşme** kaydedildi. Mevcut algoritma yalnızca aynı varlığa ait uyumlu, ardışık ve bundle dışında gelen hareket paketlerini birleştirir. Bu deneydeki trafik farkı paket birleştirmeye atfedilemez.

## Yeniden çalıştırma

Maven ile eklentiyi `clean package` komutuyla derle. `cargo test -p spica-launcher --release --no-run` çıktısındaki launcher test ikilisini kullan. Botu `cargo build -p spica-bot-bench --features fixture-encryption --release` ile derle. Sonra Windows’ta mevcut Purpur fixture ile çalıştır.

```powershell
python -B benchmarks/proxy_transport.py --seed .test-server --output $output --java (Get-Command java).Source --bots target/release/spica-bot-bench.exe --proxy-test $proxyTest --server-mask 0x3f --bot-mask 0xc0 --rounds 3 --seconds 12 --warmup 20
```

`$proxyTest` launcher test ikilisinin, `$output` yeni sonuç dizininin yoludur. `results.json` her pencerenin tick örneklerini, CPU ve trafik sayaçlarını, eşleşen üçlüleri ve özetleri içerir.

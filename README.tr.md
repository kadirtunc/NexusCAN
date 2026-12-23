<div align="center">

# NexusCAN

[English](./README.md) · **Türkçe**

**Açık kaynak CAN / CAN-FD analiz aracı. UDS Diagnostics ve Reverse Engineering özellikleriyle.**<br/>
Rust · Tauri v2 · MIT lisanslı

[![GitHub stars](https://img.shields.io/github/stars/kadirtunc/NexusCAN?style=social)](https://github.com/kadirtunc/NexusCAN/stargazers)
[![Sponsor](https://img.shields.io/github/sponsors/kadirtunc?label=Sponsor&logo=githubsponsors&color=ea4aaa)](https://github.com/sponsors/kadirtunc)
[![License: MIT](https://img.shields.io/badge/license-MIT-0ea5e9)](./LICENSE)
![Rust](https://img.shields.io/badge/core-Rust-dea584?logo=rust&logoColor=white)
![Tauri v2](https://img.shields.io/badge/desktop-Tauri%20v2-24c8db?logo=tauri&logoColor=white)
![Status](https://img.shields.io/badge/status-v0.1%20preview-f59e0b)

<table>
<tr>
<td width="50%"><img src="docs/assets/rx_tx.png" alt="Receive ekranı: canlı DBC çözümleme ve değişen baytların vurgulanması"/></td>
<td width="50%"><img src="docs/assets/ecu_graph_scan.gif" alt="Fonksiyonel UDS taraması: cevap veren ECU'lar haritada beliriyor"/></td>
</tr>
<tr>
<td align="center"><sub><b>Bus Analysis</b>: canlı DBC/KCD çözümleme, CAN-FD, multiplexer, değişen bayt vurgusu.</sub></td>
<td align="center"><sub><b>UDS Diagnostics</b>: tek fonksiyonel istek atılıyor, dört ECU cevap veriyor.</sub></td>
</tr>
</table>

<sub>Ekran görüntüleri gerçek uygulamadan alındı. Sanal ağ üzerinde çalışıyor (<code>vcan0</code> + <a href="tests/hil/ecusim">ecusim</a> ECU'ları + dahili EV/BMS simülatörü), aşağıdaki adımlarla aynısını kendiniz kurabilirsiniz.</sub>

</div>

---

## Neden yaptım

Piyasadaki ticari CAN araçları iyi ama pahalı ve kapalı. Açık kaynak olanlar trafik dinlemek için yeterli, fakat iş diagnostics tarafına gelince yetersiz kalıyor. NexusCAN'i bu ikisinin arasındaki boşluk için yazdım: önce sağlam bir CAN analiz aracı, üstüne de aynı altyapıyı kullanan bir diagnostics ortamı.

Öne çıkan noktalar:

- **Performance.** Frame'ler sabit 80 baytlık yapılarda tutuluyor, RX/TX tarafında heap tahsisi yok. Arayüz her frame için değil, saniyede 60 kez toplu güncelleniyor. Testlerde saniyede 50.000 frame'de kayıp yok.
- **DBC Support.** `.dbc` ve `.kcd` dosyaları üç aşamada derleniyor: Intel ve Motorola bit düzeni, signed ve float sinyaller, kademeli multiplexer, 64 baytlık CAN-FD mesajları, J1939 PGN'leri.
- **Safety.** Kanallar varsayılan olarak **Listen-Only** açılıyor, yani hatta hiçbir şey göndermiyor. Göndermek için **Arm** edip onaylamak gerekiyor. **Stop All TX** butonu her ekranda var.
- **Diagnostics.** Bus'taki ECU'ları bulup haritaya diziyor. Birine tıklayınca giden istekleri, gelen cevapları, NRC'leri ve ISO-TP frame'lerini hangi işleme ait olduklarıyla birlikte görüyorsunuz.
- **Reverse Engineering.** Bit bazında Heatmap, Baseline/Action karşılaştırması, Field Classifier, OBD-II ile Correlation ve adım adım daraltarak arama yapan Value Scan. Bulduğunuz sinyali direkt DBC'ye kaydedebiliyorsunuz.
- **No fake data.** Demo modu açıkça işaretli. Onun dışında hiçbir ekran uydurma değer göstermiyor.

---

## İndirme

Hazır kurulum dosyaları **[Releases](https://github.com/kadirtunc/NexusCAN/releases)** sayfasında. Her sürüm, üç işletim sisteminde tüm testler geçtikten sonra otomatik olarak yayınlanıyor.

| Platform | Dosya |
| :--- | :--- |
| Windows 10/11 x64 | `*_x64-setup.exe` (kurulum), `*.msi`, `*_x64_portable.exe` (kurulumsuz) |
| Linux x86_64 | `*.AppImage` (`chmod +x` verip çalıştırın), `*.deb`, `*.rpm` |
| macOS (Apple Silicon) | `*_aarch64.dmg` |

Dosyalar henüz imzalı değil. Windows'ta SmartScreen uyarısında "Yine de çalıştır" demeniz gerekiyor. macOS'ta uygulamayı kopyaladıktan sonra bir kere `xattr -cr /Applications/NexusCAN.app` çalıştırın. Her sürümle birlikte `SHA256SUMS.txt` de geliyor.

---

## Features

### Bus Analysis

<img src="docs/assets/trace.png" alt="Çözümlenmiş sinyallerle kronolojik trace, açılmış kademeli multiplexer frame'i ve E2E alanları" width="100%"/>

**Trace**: Her frame çözümlenmiş olarak listeleniyor, kademeli multiplexer'lar ve E2E sayaç/CRC'leri de dahil. Kayıtları istediğiniz hızda tekrar oynatabilirsiniz. `.trc` `.asc` `.blf` `.log` `.csv` içe/dışa aktarılıyor, `.mf4` içe aktarılıyor.

<table>
<tr>
<td width="50%"><img src="docs/assets/plotter.png" alt="Ayrı şeritlerde beş canlı sinyal gösteren Plotter"/></td>
<td width="50%"><img src="docs/assets/bit_matrix.png" alt="Master ve sub-switch sayfalarıyla kademeli multiplexer mesajının bit matrisi"/></td>
</tr>
<tr>
<td><b>Plotter</b>: Canvas üzerinde çok şeritli canlı grafikler. İmleç desteği var, trace'ten direkt çizdirebiliyorsunuz.</td>
<td><b>Bit Matrix</b>: Intel ve Motorola yerleşimi, kademeli multiplexer sayfalarıyla (<code>SG_MUL_VAL_</code>).</td>
</tr>
<tr>
<td width="50%"><img src="docs/assets/simulation_live.gif" alt="DBC'den üretilmiş simülasyon paneli: göstergeler, trend grafiği ve durum rozetleri canlı veriyle hareket ediyor"/></td>
<td width="50%"><img src="docs/assets/light_theme.png" alt="Açık temada Plotter"/></td>
</tr>
<tr>
<td><b>Simulation Panels</b>: DBC'den üretilen ibre, LED, grafik ve slider'lar. Canlı bus verisiyle çalışıyor.</td>
<td><b>Açık tema</b>: Bütün ekranların koyu ve açık teması var.</td>
</tr>
</table>

<details>
<summary><b>Detaylar: Receive / Transmit, error frame'ler, paneller, MF4</b></summary>

- **Receive / Transmit** (en üstteki görüntü): Her ID tek satırda güncelleniyor, sinyaller ve periyotlar canlı görünüyor. Ham veya sinyal bazlı frame'leri tek seferlik ya da periyodik gönderebilirsiniz. Değerler DBC aralığına kırpılıyor. Sağ tık menüsünden TX taslağı ekleyebilir, RX frame'lerini kopyalayabilir, sinyalleri Watch'a ekleyebilir veya mesajı DBC Studio'da açabilirsiniz.
- **Error Frames**: Bit, stuff, form, ACK, CRC hataları ve error-passive / bus-off geçişleri okunabilir şekilde gösteriliyor. Frame'leri metin olarak kopyalayıp yapıştırabilirsiniz.
- **Ayrı pencerede Trace**: Kayıt sürerken **Open in new window** ile ayırıp **Return to main window** ile geri alabilirsiniz. Pause görünümü yerinde tutuyor, yukarı kaydırınca otomatik kaydırma duruyor.
- **MF4 içe aktarma**: **Trace → Aç** ile ASAM MDF4 dosyasındaki ham CAN / CAN FD frame'leri yükleniyor. Kanallar, zamanlama, bayraklar ve payload korunuyor. Bir dosyadan en fazla 100.000 frame alınabiliyor.
- **Connections Dock**: Bütün bus'lar adaptörü, modu ve durumuyla listeleniyor. **Debug Console**: Backend ve arayüz olaylarını kategorilere ayırarak gösteren, ayrı pencereye alınabilen bir konsol.

</details>

### DBC Editor

<img src="docs/assets/dbc_editor.png" alt="DBC editörü: sürükle-taşı bit yerleşimi ve çakışma doğrulamasıyla mesaj özellikleri penceresi" width="100%"/>

<table>
<tr>
<td width="50%"><img src="docs/assets/comm_matrix.png" alt="Mesaj ve sinyal bazında TX/RX gösteren ECU iletişim matrisi"/></td>
<td width="50%"><img src="docs/assets/network_nodes.png" alt="ECU'lar arasındaki TX/RX bağlantılarını gösteren ağ düğümleri grafiği"/></td>
</tr>
<tr>
<td><b>Communication Matrix</b>: Bir hücreye tıklayınca mesajın veya sinyalin TX/RX ataması değişiyor.</td>
<td><b>Network Nodes</b>: Hangi ECU kime ne gönderiyor, grafik üzerinde görünüyor.</td>
</tr>
</table>

**Edit DB** ile mesajları, sinyalleri, ECU'ları ve değer tablolarını düzenleyip **Save** veya **Save As** ile kaydedebilirsiniz. Bit yerleşiminde sinyali sürükleyerek başlangıç bitini değiştirebilirsiniz.

### Bağlantılar ve donanım

<img src="docs/assets/connections.png" alt="CSS Electronics CANsub sürücüsü seçili Connection Profile Editor" width="100%"/>

Tek bir profil editöründen SocketCAN, gs_usb / candleLight, SLCAN, PCAN-Basic, Kvaser, Vector XL, CSS Electronics CANsub ve `mock0` simülatörü ayarlanabiliyor. Bütün kanallar **Listen-Only** modunda açılıyor.

<details>
<summary><b>Detaylar: CANsub</b></summary>

**CSS Electronics [CANsub.2](https://www.csselectronics.com/products/can-fd-usb-interface-ethernet-cansub-2) / [CANsub.4](https://www.csselectronics.com/products/can-bus-interface-usb-ethernet-cansub-4)** adaptörleri Windows, macOS ve Linux'ta USB veya Ethernet üzerinden bağlanabiliyor. mDNS ile bulunan cihazı seçebilir ya da host/IP ve Device ID ile kendiniz ekleyebilirsiniz. Sürücü donanım zaman damgalarını kullanıyor ve Listen-Only modunu cihazın kendisi uyguluyor. Panic Stop, cihazdaki TX kuyruğunu ve periyodik gönderimleri de temizliyor.

`nexuscan cansub-selftest <host>` komutu Listen-Only alım istatistiklerini, saat farkını ve error frame'leri JSON olarak raporluyor. İsteğe bağlı iki kanallı TX loopback testi de yapılabiliyor.

</details>

### Safety

<img src="docs/assets/tx_control.png" alt="TX modu: Bus 2 Listen-Only, Arm butonu ve yanında Stop All TX" width="62%"/>

TX durumu her zaman görünüyor. Bir bus'ı arm etmek açık onay istiyor. **Stop All TX** periyodik gönderimleri iptal ediyor, bütün bus'ları disarm ediyor ve diagnostics bağlantılarını kapatıyor. `vcan0` üzerinde bağımsız bir dinleyiciyle 1000 kez denendi: Stop'tan sonra hatta tek bir frame bile çıkmadı.

<details>
<summary><b>Detaylar: Hardware Listen-Only, adaptör kontrolleri</b></summary>

- **Stop All TX**, o anda TX kapısından geçmiş bir yazma varsa onun bitmesini bekliyor. Bekleme en fazla 250 ms sürüyor, aşılırsa raporlanıyor.
- **Hardware Listen-Only (opsiyonel)**: *Require hardware Listen-Only* açıksa, sadece yazılımsal kilit sunabilen bir adaptör hiç açılmıyor. Her bus'ın yanındaki rozet gerçekte hangi korumanın olduğunu gösteriyor: donanım, yazılım veya sanal.
- **Adaptörlere körü körüne güvenilmiyor**: SLCAN sürücüsü, adaptörün listen-only komutuna verdiği cevabı gerçekten kontrol ediyor. Sanal SocketCAN arayüzleri isminden değil, kernel bilgisinden tespit ediliyor.

</details>

### UDS Diagnostics

<img src="docs/assets/ecu_graph.png" alt="Dört ECU'lu harita, BMS seçili ve kimlik bilgileri okunmuş" width="100%"/>

**ECU Graph**: Fonksiyonel taramayla (11-bit veya 29-bit) ECU'ları buluyor. VIN, parça no, seri no ve SW/HW bilgilerini otomatik okuyor, her ECU'nun DTC sayısını ve oturumunu gösteriyor.

<table>
<tr>
<td width="50%"><img src="docs/assets/traffic_dock.png" alt="ISO-TP frame'lerine açılmış çok frame'li cevap"/></td>
<td width="50%"><img src="docs/assets/flow_editor.png" alt="Start, ECU Flasher ve End bloklarından oluşan Flow Editor akışı"/></td>
</tr>
<tr>
<td><b>Traffic Dock</b>: Her istek ISO-TP frame'lerine açılıyor, P2 / STmin zamanlamaları kontrol ediliyor.</td>
<td><b>Flow Editor</b>: UDS, flash, mantık ve döngü blokları. Akışlar sürüm olarak saklanıyor.</td>
</tr>
<tr>
<td width="50%"><img src="docs/assets/did_inspector.png" alt="ISO 14229-1 Annex C kimlik DID'lerini okuyan DID Inspector"/></td>
<td width="50%"><img src="docs/assets/uds_console.png" alt="VIN okuyan UDS konsolu"/></td>
</tr>
<tr>
<td><b>DID Inspector</b>: F180–F19F kimlik aralığının tamamı. ECU'dan gelen NRC olduğu gibi gösteriliyor.</td>
<td><b>UDS Console</b>: İstediğiniz servisi fiziksel veya fonksiyonel adreslemeyle gönderebiliyorsunuz.</td>
</tr>
</table>

<details>
<summary><b>Detaylar: keşif, DTC, flash, SecurityAccess, Workbench</b></summary>

- **Passive Discovery**: Hiçbir şey göndermeden, sadece trafiği dinleyerek tester ↔ ECU çiftlerini buluyor. Listen-Only modunda çalışıyor, Panic Stop'tan etkilenmiyor. **Physical Sweep** ise ID'leri TX kapısı üzerinden tek tek deniyor, Stop veya disarm olunca duruyor. 11-bit, 29-bit ve ISO 15765-2 adresleme formatları destekleniyor.
- **DTC Reports**: `0x19` rapor tipleri durum maskeleri çözümlenmiş olarak gösteriliyor, klasik `19 02` taraması da var.
- **ECU Flashing**: `34` / `36` / `37` servisleriyle flash. Bootloader simülatörü ve `vcan0` üzerinde uçtan uca testleri var. Stop'tan sonra hiçbir silme veya yazma yapılmıyor.
- **SecurityAccess**: Seed/key profilleri. Üreticinin `GenerateKeyEx` DLL'leri ayrı bir 32/64 bit yardımcı süreçte çalışıyor. Harici program ve HTTP servisi de kullanılabiliyor.
- **ECU Registry**: Araçlar, gruplar ve ECU'lar proje içinde saklanıyor. `.nexusecu.json` olarak içe/dışa aktarılabiliyor.
- **Workbench**: Satırlarda ECU'lar, sütunlarda onlara bağlı bloklar var. Her çalışmanın kaydı ayrı tutuluyor.
- **Diagnostic Simulation**: UDS DID'lerine veya OBD-II PID'lerine bağlanan gösterge panelleri. Run'a basmadan hiçbir sorgu gönderilmiyor. OBD-II Mode 01 canlı PID'ler de var.

</details>

### Reverse Engineering

<table>
<tr>
<td width="50%"><img src="docs/assets/reverse_engineering.png" alt="0x101 için alan sınıflandırıcısıyla sniffer heatmap"/></td>
<td width="50%"><img src="docs/assets/signal_inspector.png" alt="Ham bitlerden 16-bit signed aday sinyali çizen Signal Inspector"/></td>
</tr>
<tr>
<td><b>Heatmap + Field Classifier</b>: Bit bazında değişim sıklığı. Sayaçlar, checksum'lar, bayraklar ve fiziksel değerler otomatik bulunuyor.</td>
<td><b>Signal Inspector</b>: Bitleri sürükleyerek seçiyorsunuz, aday sinyal canlı çiziliyor. Görseldeki motor hızı ham bitlerden bulundu.</td>
</tr>
</table>

Tamamen pasif çalışıyor, hatta hiçbir şey göndermiyor.

<details>
<summary><b>Detaylar: Baseline → Action, korelasyon, Value Scan, DBC'ye kaydetme</b></summary>

- **Baseline → Action**: Hiçbir şey yapmadan *Baseline* kaydı alıyorsunuz, sonra butona basarken *Action* kaydı alıyorsunuz. Ekranda sadece sizin hareketinizle değişen bitler kalıyor, sayaçlar ve gürültü eleniyor. `M` tuşuyla işaret koyabiliyorsunuz.
- **Field Classifier**: Sabit bitleri, 2/4/8 bit sayaçları, XOR8 / SUM8 / CRC8 SAE-J1850 / CRC8 AUTOSAR checksum'larını, bayrakları ve fiziksel değerleri buluyor. Her ID'nin periyodunu ve jitter'ını gösteriyor. CAN-FD'de 512 bitin tamamı görünüyor ve saniyede 50.000 frame'de bile frame kaybı olmuyor.
- **Correlation**: Bir OBD-II PID'i, koyduğunuz işaretler veya başka bir aday referans alınıyor. Bütün bit kombinasyonları deneniyor (yaklaşık 6.200 aday, ~0,1 saniyede), ölçek ve ofset hesaplanıyor. ±500 ms'ye kadar gecikme de bulunuyor.
- **Value Scan**: *Değişti / değişmedi / arttı / azaldı / N arttı / T ms sabit kaldı* seçenekleriyle adım adım daraltıyorsunuz. Son sekiz adım geri alınabiliyor. Bir milyon aday yaklaşık 50 ms'de taranıyor.
- **Save to DBC**: Bulduğunuz sinyaller kaynak bilgisiyle birlikte taslak olarak kaydediliyor. *Apply to bus* ile `RE_found.dbc` olarak yükleniyor, isterseniz ayrı bir dosya olarak dışa aktarabilir veya mevcut DBC'nize ekleyebilirsiniz. Üretilen her DBC tekrar okunup bit bit doğrulanıyor.

</details>

### AI Co-pilot (MCP Server)

Uygulamanın içindeki [Model Context Protocol](https://modelcontextprotocol.io) sunucusu sayesinde Claude Code gibi bir asistan analizörün gördüğü veriyi okuyabiliyor. Örneğin *"Bus 0'da en yoğun ID'ler hangileri?"* veya *"BMS_Status'ü son 10 saniye için özetle"* diye sorabilirsiniz. Sunucu **varsayılan olarak kapalı**, durum çubuğundaki `MCP` göstergesinden başlatılıyor.

```bash
claude mcp add --transport http nexuscan http://127.0.0.1:17800/mcp \
  --header "Authorization: Bearer <TOKEN>"
```

<details>
<summary><b>Detaylar: 50 araç ve güvenlik kuralları</b></summary>

| Grup | Araç | Asistan ne yapabiliyor |
| :--- | :---: | :--- |
| Live | 9 | Uygulama ve bus durumu, cihazlar ve sürücüler, canlı mesaj tablosu, canlı sinyal değerleri ve istatistikleri, periyodik TX listesi, son trace penceresi |
| Trace | 4 | Kayıtları listeleme, özetleme ve sorgulama, bir sinyali zaman serisi olarak çıkarma |
| Database | 8 | Yüklü DBC/KCD bilgisi, sinyal arama, mesajlar ve ECU'lar, frame çözme / kodlama, parser uyarıları |
| Diagnostics | 4 | UDS oturum bilgisi, istek/cevap akışı, ISO-TP frame'leri, pasif ECU keşfi |
| Reverse Engineering | 6 | Heatmap durumu, bit serileri, korelasyon, Value Scan sonuçları, DBC taslağı üretme |
| Workspace | 4 | Projeler, trace karşılaştırma, Debug Console olayları |
| Runs & Flows | 4 | Workbench çalıştırma geçmişi, flow kütüphanesi |
| UI Co-pilot | 11 | Arayüz durumunu okuma, sekme değiştirme, mesaj seçme, Trace filtresi, Plotter'a sinyal ekleme, DBC'den Simulation paneli oluşturma, Simulation panelini içe / dışa aktarma (`.nexuspanel.json`, generator'lar devre dışı içe aktarılır), bildirim gösterme, size evet/hayır sorusu sorma, Active Bus onayı isteme |

**Güvenlik.** MCP, bağlı tek bir kanal için **Arm Active Bus** isteği gönderebilir. Her istek için masaüstü uygulamasında yeniden onay gerekiyor ve kayıtlı bağlantı profili korunuyor. MCP araçları CAN frame'i gönderemez, UDS servisi çalıştıramaz, flash yapamaz, seed/key hesaplayamaz, replay başlatamaz veya dosya yazamaz. Sunucu yalnızca `127.0.0.1`'i dinliyor ve her başlatmada yeni, rastgele bir token istiyor. Loopback olmayan `Host`/`Origin` başlıklarını reddediyor, her çağrıyı Debug Console'a (`MCP` kategorisi) yazıyor ve SecurityAccess / Authentication verisini gizliyor. Ana pencere kapanınca sunucu da duruyor.

</details>

---

## Donanım olmadan denemek

Gerekenler: SocketCAN destekli Linux (`vcan` ve `can-isotp` modülleri), Rust ve Node.js 20+.

```bash
git clone https://github.com/kadirtunc/NexusCAN.git && cd NexusCAN

# 1. Sanal CAN bus ve dört sanal UDS ECU (genel, BMS, inverter, şarj cihazı)
sudo ./scripts/setup_vcan.sh
sudo modprobe can-isotp
make -C tests/hil/ecusim
cd tests/hil/ecusim
./build/ecusim -i vcan0 -c config/manual.json           --req 0x7E0 --resp 0x7E8 --func 0x7DF &
./build/ecusim -i vcan0 -c config/manual-bms.json       --req 0x7E1 --resp 0x7E9 --func 0x7DF &
./build/ecusim -i vcan0 -c config/manual-inverter.json  --req 0x7E5 --resp 0x7ED --func 0x7DF &
./build/ecusim -i vcan0 -c config/manual-charger.json   --req 0x7E7 --resp 0x7EF --func 0x7DF &
cd ../../..

# 2. Backend ve arayüz (ikisi de sadece 127.0.0.1'de çalışır)
cargo run --release -p nexus-hal --bin nexus_bridge &
npm install && npm run dev        # tarayıcıda http://localhost:5173
```

Sonra: **Create project → Connections → Add Test Simulator (mock0)** ile simüle EV/BMS trafiğini açın. **SocketCAN `vcan0`** ekleyin, sağ üstteki **TX** butonundan arm edin ve **Diagnostics → ECU Graph → Scan Bus** ile ECU'ları tarayın.

> Masaüstü uygulaması (Tauri) aynı arayüzü ve backend'i kullanıyor. Kurulum dosyaları [Releases](https://github.com/kadirtunc/NexusCAN/releases) sayfasında.

---

## Mimari

```mermaid
flowchart LR
    subgraph HW["CAN kaynakları"]
        SC[SocketCAN<br/>can* / vcan*]
        SL[SLCAN<br/>seri / USB-CDC]
        GU[gs_usb / candleLight<br/>PCAN-Basic]
        MK[mock0 / mock1<br/>EV + BMS simülatörü]
        RP[Replay<br/>.blf .asc .trc .log]
    end
    subgraph Core["Rust backend"]
        HAL[nexus-hal<br/>RawCanFrame 80 B · TX gate]
        NET[nexus-netdb<br/>DBC/KCD derleyici]
        PRO[nexus-protocols<br/>ISO-TP · UDS client · discovery]
        ST[60 Hz StateTable]
    end
    UI[React arayüz<br/>Tauri IPC veya yerel bridge]
    HW --> HAL --> ST --> UI
    HAL <--> PRO
    NET --> ST
    PRO -- UDS konuşmaları + ISO-TP frame'leri --> UI
```

| Crate | Görevi |
|---|---|
| `nexus-core` | `RawCanFrame` (80 bayt, 64 baytlık CAN-FD verisi), zaman damgası |
| `nexus-hal` | Adaptör sürücüleri, Listen-Only / Arm / Panic Stop kontrolü, diagnostics (discovery, sweep, DTC, flash), replay, 60 Hz veri akışı, Reverse Engineering motoru |
| `nexus-netdb` | `.dbc` / `.kcd` derleyici, sinyal çözümleme ve kodlama, DBC yazıcı |
| `nexus-protocols` | UDS client, ECU discovery, ISO-TP, SAE J1939 (PGN, BAM/CMDT, adres talebi, DM1/DM2), flash akışı |
| `nexus-seedkey-native` / `-host` | SecurityAccess anahtar sağlayıcıları (üretici DLL'lerini ayrı süreçte çalıştırır) |
| `nexus-ecu-sim` | Testler için UDS ECU ve bootloader simülatörü |
| `nexus-cli` | Arayüzsüz çalışan ajan (her zaman Listen-Only) |

---

## Durum

NexusCAN şu an **v0.1 önizleme** aşamasında. Neyin hazır, neyin yolda olduğu aşağıda. Her sürümdeki değişiklikler [CHANGELOG.md](CHANGELOG.md) dosyasında, uygulamada da **Yardım → Değişiklik Günlüğü** altında.

| Alan | Hazır | Sırada |
|---|---|---|
| Adapters | SocketCAN (Linux), SLCAN (tüm işletim sistemleri), mock simülatörler, dosyadan oynatma. **gs_usb / candleLight** (sürücü kurulumu gerektirmez), **PCAN-Basic** ve **[CANsub.2](https://www.csselectronics.com/products/can-fd-usb-interface-ethernet-cansub-2) / [CANsub.4](https://www.csselectronics.com/products/can-bus-interface-usb-ethernet-cansub-4)** sürücüleri yazıldı. | gs_usb ve PCAN için gerçek donanım testleri, Kvaser, Vector XL |
| Safety | Varsayılan Listen-Only, opsiyonel Hardware Listen-Only, onaylı Arm, Stop All TX | Tüm adaptörlerde donanım Listen-Only doğrulaması |
| Diagnostics | UDS client, ECU Graph, Passive Discovery, Physical Sweep, Traffic Dock, DID / DTC / UDS Console, OBD-II, flash, seed/key, ECU kayıtları, Flow Editor, Workbench, Diagnostic Simulation | Workbench'te toplu çalıştırma ve rapor, çok ECU'lu akışlar, ODX/CDD |
| Recording | Trace kaydı ve replay, BLF/ASC/TRC/CSV/candump, ASAM MF4 içe aktarma | Tetiklemeli kayıt, ASAM MF4 dışa aktarma |
| Reverse Engineering | Heatmap, Baseline/Action, Field Classifier, Signal Inspector, Correlation, Save to DBC, Value Scan | Kayıtlı log üzerinde analiz, iki log karşılaştırma, seçici replay, aktif tarayıcılar |
| Protocols | UDS (ISO 14229), ISO-TP (ISO 15765-2), SAE J1939 | J1939 arayüzü, CANopen, XCP |
| Platforms | Linux (test edildi), tarayıcı modu; Windows, Linux ve macOS (Apple Silicon) kurulum dosyaları | Kod imzalama, Intel Mac sürümü |
| Experimental | NexusCloud istemcisi ve ajan: kodu repoda, **yayınlanan sürümlerde kapalı** | NexusCloud sunucusu, ajan sürümleri |

### İleride (deneysel)

- **NexusCloud** *(açık kaynak, kendi sunucunuzda)*: Ekip için ortak DBC kütüphanesi, paylaşılan kayıtlar.
- **NexusCAN Agent**: Test tezgâhlarını ve araçları uzaktan izlemek için. Her zaman Listen-Only, uzaktan veri göndermek tasarım gereği yok.

---

## Teşekkürler

NexusCAN'in arkasında bu projelerin emeği var:

- **[linux-can / can-utils](https://github.com/linux-can/can-utils)** ve SocketCAN ekibi
- Collin Kidder'ın **[SavvyCAN](https://github.com/collin80/SavvyCAN)** projesi
- Nick Kirkby'nin **[driftregion/iso14229](https://github.com/driftregion/iso14229)** kütüphanesi: projedeki sanal ECU'ların tamamı bunun üzerinde çalışıyor
- **[`automotive`](https://github.com/I-CAN-hack/automotive)**: UDS istemcisinin ISO-TP / UDS altyapısı
- Pier-Yves Lessard'ın **[udsoncan](https://github.com/pylessard/python-udsoncan)** ve **[can-isotp](https://github.com/pylessard/python-can-isotp)** kütüphaneleri: sanal ECU'lar bunlarla çapraz doğrulanıyor
- **[candleLight / gs_usb](https://github.com/candle-usb/candleLight_fw)** açık donanım topluluğu
- **[cantools](https://github.com/cantools/cantools)**, **[canmatrix](https://github.com/ebroecker/canmatrix)** ve **[Kayak](https://github.com/dschanoeh/Kayak)**
- **[PlotJuggler](https://github.com/facontidavide/PlotJuggler)**
- **[Tauri](https://github.com/tauri-apps/tauri)**, **[Tokio](https://github.com/tokio-rs/tokio)**, **[Rhai](https://github.com/rhaiscript/rhai)**, **[React](https://github.com/facebook/react)** ve Rust / web ekosistemi

Desteği için ayrıca teşekkürler: **[@emrylmzkk](https://github.com/emrylmzkk)**

Lisanslarıyla birlikte tam liste: [ACKNOWLEDGMENTS.md](./ACKNOWLEDGMENTS.md)

---

## Katkı

Issue ve PR'lara açığım. Özellikle şunlar çok işe yarar:
- Donanım testleri (Windows / macOS'ta gs_usb, PCAN, Kvaser)
- Protokol tecrübesi (J1939, CANopen, ODX)
- Gerçek araçlardan alınmış trace dosyaları

Proje Claude Code ile yapay zekâ destekli olarak geliştiriliyor. Protokol tarafı `vcan0`, ISO-TP kernel soketleri ve `ecusim` test ortamıyla doğrulanıyor.

## İletişim

NexusCAN işinize yaradıysa **[GitHub Sponsors](https://github.com/sponsors/kadirtunc)** üzerinden destek olabilirsiniz. Gelen destek test donanımlarına (gs_usb, PCAN, Kvaser, gerçek UDS ECU'ları) ve geliştirmeye gidiyor.

**İş teklifi, sponsorluk, iş birliği veya ticari destek** için: **[kdrtnc35@gmail.com](mailto:kdrtnc35@gmail.com)**

Hata ve öneriler için lütfen [GitHub issue](https://github.com/kadirtunc/NexusCAN/issues) açın, böylece cevaptan herkes faydalanır. Güvenlik açığı bildirmek için [SECURITY.md](./SECURITY.md) dosyasına bakın.

## Yıldız geçmişi

<a href="https://star-history.com/#kadirtunc/NexusCAN&Date">
  <img src="https://api.star-history.com/svg?repos=kadirtunc/NexusCAN&type=Date" alt="Yıldız geçmişi" width="70%"/>
</a>

## Lisans

[MIT](./LICENSE) © Kadir Tunç

<sub>NexusCAN bağımsız bir açık kaynak projesidir. Vector Informatik, PEAK-System, Kvaser, ETAS, Bosch veya SAE International ile bir bağlantısı yoktur. Ürün adları sahiplerinin ticari markalarıdır.</sub>

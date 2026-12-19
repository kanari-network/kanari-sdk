# คู่มือ zkLogin (ตั้งค่า, ใช้งาน, และคำสั่งบนเชน)

เอกสารนี้เป็นคู่มือใช้งานจริงสำหรับ zkLogin ในโปรเจกต์นี้

> **สำคัญ**
>
> - `setup-circuit` (แบบ local) เป็น **demo เท่านั้น** และมี toxic waste ห้ามใช้กับ production
> - ระบบ zkLogin เป็นแบบ **fail-closed** ถ้าตั้งค่า policy/pin ไม่ครบ ระบบจะปฏิเสธ zkLogin bundle

## เอกสารที่เกี่ยวข้อง

- [ZKLOGIN_CEREMONY.md](ZKLOGIN_CEREMONY.md) - checklist สำหรับ ceremony และความน่าเชื่อถือฝั่ง production

---

## 1. ภาพรวม (ตาม implementation ปัจจุบัน)

- ใช้ OIDC login + Groth16 binding proof
- Ephemeral key เป็นแบบ hybrid (Ed25519 + ML-DSA-65)
- Proof mode ตรวจความถูกต้องของ binding (salt/sub/randomness) เทียบกับ VK fingerprint ที่ถูก pin
- การจัดการ VK pin บนเชนทำผ่าน `kanari_system::authenticator_state` (shared object, admin เท่านั้น)

---

## 2. สิ่งที่ต้องมี

- รันโปรเจกต์นี้ด้วย Rust/Cargo ได้
- มี Google OAuth Client ID (`aud`) สำหรับ flow ที่จะใช้งาน
- มี salt service endpoint ที่เรียกได้ (`<base>/zklogin/salt`)
- ถ้าจะ pin VK บนเชน ต้องมีสิทธิ์ admin ของ `AuthenticatorState`

ตรวจคำสั่ง CLI:

```powershell
cargo run -p kanari -- zklogin --help
```

---

## 3. ขั้นตอน Local/Dev แบบครบ (Demo เท่านั้น)

### ขั้นที่ 1: สร้าง PK/VK (Demo setup)

คำสั่งนี้สร้าง proving key, verifying key และ transcript สำหรับการ setup แบบ local

```powershell
cargo run -p kanari -- zklogin setup-circuit `
  --iss "https://accounts.google.com" `
  --aud "YOUR_GOOGLE_CLIENT_ID.apps.googleusercontent.com" `
  --out-pk .\zklogin.pk `
  --out-vk .\zklogin.vk `
  --contributor local-dev `
  --out-transcript .\zklogin.vk.transcript.json
```

ไฟล์ที่ได้:

- `zklogin.pk` (proving key)
- `zklogin.vk` (verifying key)
- `zklogin.vk.transcript.json` (มี `vk_fingerprint_hex`)

### ขั้นที่ 2: หา VK Fingerprint (Pin)

Pin คือ VK fingerprint ขนาด 32 bytes (hex 64 ตัวอักษร)

```powershell
(Get-Content .\zklogin.vk.transcript.json | ConvertFrom-Json).vk_fingerprint_hex
```

ค่านี้ใช้กับ:

- `zklogin verify-proof --pin ...`
- คำสั่ง Move `add_vk_pin` บนเชน

### ขั้นที่ 3: ตั้งค่า Salt Service (จำเป็นสำหรับ login)

`zklogin login` ต้องใช้ salt service เสมอ (ไม่รองรับ device-local salt)

Client จะเรียก:

- `POST <base>/zklogin/salt`

ตัวอย่าง env ฝั่ง client:

```powershell
$env:KANARI_ZKLOGIN_SALT_SERVICE_URL="http://127.0.0.1:19001"
```

หมายเหตุ:

- ใช้ `http://127.0.0.1...` ได้เฉพาะ loopback (dev)
- ถ้าไม่ใช่ loopback ต้องใช้ `https://`
- ฝั่ง node/service ต้องตั้งค่า salt master key/passphrase ให้พร้อม (ดูหัวข้อ 6)

### ขั้นที่ 4: Login (สร้าง zkLogin session)

```powershell
cargo run -p kanari -- zklogin login --salt-service "http://127.0.0.1:19001"
```

หรือ

```powershell
$env:KANARI_ZKLOGIN_SALT_SERVICE_URL="http://127.0.0.1:19001"
cargo run -p kanari -- zklogin login
```

เมื่อ login สำเร็จ จะมี session ถูกบันทึกไว้ในเครื่อง เพื่อใช้ตอน `prove`

### ขั้นที่ 5: สร้าง Proof Package

```powershell
cargo run -p kanari -- zklogin prove `
  --pk .\zklogin.pk `
  --out .\zklogin-proof.json
```

ถ้ามีหลาย session ให้ระบุ address:

```powershell
cargo run -p kanari -- zklogin prove `
  --address 0xYOUR_ADDRESS `
  --pk .\zklogin.pk `
  --out .\zklogin-proof.json
```

### ขั้นที่ 6: ตรวจ Proof แบบ Offline (ต้องใส่ pin)

```powershell
cargo run -p kanari -- zklogin verify-proof `
  --package .\zklogin-proof.json `
  --pin <VK_FINGERPRINT_HEX_64_CHARS>
```

ตัวอย่าง:

```powershell
cargo run -p kanari -- zklogin verify-proof `
  --package .\zklogin-proof.json `
  --pin 1bb7cd8a4a10325a89109122e0222723679eb7591b8532eb0e0e54421de7756a
```

`--pin` เป็นค่าบังคับ (ระบบไม่รับการ verify แบบไม่ pin)

---

## 4. คำสั่ง Move บนเชน (จัดการ VK Pin)

โมดูล:

- Package: `0x2`
- Module: `kanari_system::authenticator_state`
- Shared object: `AuthenticatorState` (สร้างตอน genesis)

### ฟังก์ชัน

| ฟังก์ชัน                                      | สิทธิ์         | หน้าที่                         |
| --------------------------------------------- | -------------- | ------------------------------- |
| `add_vk_pin(state, pin: vector<u8>, ctx)`     | Admin เท่านั้น | เพิ่ม VK fingerprint (32 bytes) |
| `remove_vk_pin(state, pin: &vector<u8>, ctx)` | Admin เท่านั้น | ลบ VK fingerprint               |
| `admin(state)`                                | อ่านค่า        | คืนค่า admin address            |
| `vk_pins(state)`                              | อ่านค่า        | คืนรายการ pin                   |
| `vk_pin_count(state)`                         | อ่านค่า        | จำนวน pin                       |
| `contains_pin(state, &pin)`                   | อ่านค่า        | ตรวจว่ามี pin นี้หรือไม่        |

### เพิ่ม VK Pin

```powershell
cargo run -p kanari -- move call `
  --package 0x2 `
  --module authenticator_state `
  --function add_vk_pin `
  --args 0x<AUTHENTICATOR_STATE_OBJECT_ID> hex:<VK_FINGERPRINT_HEX_64_CHARS>
```

### ลบ VK Pin

```powershell
cargo run -p kanari -- move call `
  --package 0x2 `
  --module authenticator_state `
  --function remove_vk_pin `
  --args 0x<AUTHENTICATOR_STATE_OBJECT_ID> hex:<VK_FINGERPRINT_HEX_64_CHARS>
```

หมายเหตุ:

- ผู้เซ็นต้องเป็น admin ของ `AuthenticatorState`
- ถ้า pin list ว่าง ระบบจะ reject proof-mode zkLogin แบบ fail-closed
- Object ID แตกต่างกันตาม network/genesis

---

## 5. การตั้งค่า Node/Operator (Admission และ Services)

### 5.1 ตัวแปรแวดล้อม Admission Policy

อ่านตอน node startup ถ้าค่าผิดรูปแบบ node จะ fail (fail-closed)

| ตัวแปร                                | จำเป็นเมื่อ             | ความหมาย                                        |
| ------------------------------------- | ----------------------- | ----------------------------------------------- |
| `KANARI_ZKLOGIN_ALLOWED_ISSUERS`      | JWT mode                | รายการ issuer ที่อนุญาต (คั่นด้วย comma)        |
| `KANARI_ZKLOGIN_ALLOWED_AUDIENCES`    | JWT mode                | รายการ audience ที่อนุญาต (คั่นด้วย comma)      |
| `KANARI_ZKLOGIN_JWKS_PATH`            | JWT mode (หรือ JSON)    | path ไปยัง JWKS snapshot                        |
| `KANARI_ZKLOGIN_JWKS_JSON`            | JWT mode (หรือ PATH)    | JWKS JSON แบบ inline (เลือกอย่างใดอย่างหนึ่ง)   |
| `KANARI_ZKLOGIN_REPLAY_TTL_SECS`      | ไม่บังคับ               | TTL ของ replay guard (default `3600`)           |
| `KANARI_ZKLOGIN_CHAIN_EPOCH`          | ไม่บังคับ               | epoch เริ่มต้นที่ใช้ตรวจ admission              |
| `KANARI_ZKLOGIN_SALT_PASSPHRASE`      | Salt service            | passphrase สำหรับถอดรหัส salt master key        |
| `KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE` | Salt service (ทางเลือก) | ไฟล์ passphrase (เลือกอย่างใดอย่างหนึ่ง)        |
| `KANARI_ZKLOGIN_PK_PATH`              | ไม่บังคับ               | path ของ proving key สำหรับเสิร์ฟ `/zklogin/pk` |
| `KANARI_STATE_DB`                     | ไม่บังคับ               | data dir สำหรับ path ค่าเริ่มต้น                |

### 5.2 Salt Service

- Login ต้องใช้ salt service (`/zklogin/salt`)
- Salt master key เป็นความลับสำคัญของ operator
- Production ควรใช้ passphrase/secret file/KMS injection และใช้ HTTPS (นอก loopback)

### 5.3 การเสิร์ฟ PK (ถ้าต้องการ)

- Node สามารถเสิร์ฟ proving key ผ่าน `GET /zklogin/pk`
- ใช้ `KANARI_ZKLOGIN_PK_PATH` เพื่อ override path

---

## 6. Checklist สำหรับ Production (สรุป)

1. ห้ามใช้ VK จาก local `setup-circuit` ใน production
2. ทำ Groth16 ceremony จริงและตรวจ transcript ได้ (ดู `ZKLOGIN_CEREMONY.md`)
3. Pin เฉพาะ VK fingerprint ที่มาจาก ceremony
4. ตั้งค่า node admission policy และ salt service ให้ครบและปลอดภัย
5. ใช้ HTTPS สำหรับ endpoint ที่ไม่ใช่ loopback
6. ทำ backup/restore drill และ hardening ด้านปฏิบัติการ
7. ทำ security audit และผ่าน readiness gates ก่อนเปิดใช้งานจริง

---

## 7. การใช้งานบนมือถือ

- รองรับการสร้าง proof ผ่าน FFI (`zklogin_prove`) สำหรับ mobile
- แต่แอปมือถือยังต้องมี flow ครบ: login/session, salt service, PK/VK/pin ที่ตรงกัน
- การสร้าง proof ใช้ทรัพยากรสูง ควรวัดผลบนเครื่องจริงหรือใช้ prover service
- การหมุน pin (`add_vk_pin/remove_vk_pin`) เป็นธุรกรรม governance บนเชน ไม่ใช่ action อัตโนมัติในแอป

---

## 8. ปัญหาที่พบบ่อย

| อาการ                                   | สาเหตุที่พบบ่อย                        | วิธีแก้                                                         |
| --------------------------------------- | -------------------------------------- | --------------------------------------------------------------- |
| `Error: no zkLogin session found (...)` | ยังไม่ได้ login หรือไม่มี session      | รัน `kanari zklogin login` ก่อน                                 |
| `Error: no salt service configured ...` | ไม่ได้ส่ง URL salt service             | ใส่ `--salt-service` หรือ set `KANARI_ZKLOGIN_SALT_SERVICE_URL` |
| `verify-proof` ไม่ผ่าน (pin mismatch)   | ใช้ pin ไม่ตรงกับ VK ชุดที่สร้าง proof | ใช้ `vk_fingerprint_hex` จาก transcript/VK ชุดเดียวกัน          |
| ถูก reject บน chain (proof-mode)        | ยังไม่ pin VK หรือ policy ไม่ครบ       | pin VK บน `AuthenticatorState` และตรวจ config ตอน start node    |
| login ได้แต่ address เปลี่ยนคนละเครื่อง | ใช้ salt service/context ไม่ตรงกัน     | ใช้ salt service URL/การตั้งค่าเดียวกันทุกเครื่อง               |

# gongikmap v2 (Rust)

내 주소 기준으로 선택한 지역(광역 시·도 및 시·군·구)의 공익모아(사회복무요원) 기관 목록을 직선거리 순으로 정렬하고, 상위 N개 기관의 자동차·대중교통 소요시간과 복무지별 경쟁률·스택 당첨 확률·역대 이력을 조회하는 로컬 웹 앱입니다.

- **런타임**: Rust 단일 바이너리 (`tiny_http`, `ureq` + `rustls`, `serde`, `serde_json`), 정적 자산 바이너리 내장(실행 위치 무관 실행 지원) 및 8-스레드 동시 요청 처리
- **무상태(No Disk Cache)**: SQLite나 캐시 파일을 쓰지 않습니다. 프로세스 수명 동안 주소 지오코딩·지역 목록만 인메모리 `Mutex<HashMap>`/`Mutex<Option>`에 메모이즈합니다.
- **기획·로드맵**: [docs/PLANNING_IDEAS.md](docs/PLANNING_IDEAS.md) 참고

## 실행 방법

```sh
cargo run --release
```

기본 주소는 `http://127.0.0.1:8770`입니다. (필요 시 `HOST`, `PORT` 환경변수로 변경 가능)

## 테스트 실행

네트워크를 사용하지 않는 오프라인 단위 테스트를 실행합니다.

```sh
cargo test
```

## API 엔드포인트

### `GET /`
`web/index.html`, `web/app.js`, `web/competition.js`, `web/style.css` 정적 파일을 제공합니다(로컬 파일이 있으면 우선 사용하고, 없으면 바이너리에 내장된 자산을 제공합니다). `GET /favicon.ico`는 `204`를 반환합니다.

웹 UI는 두 개의 탭을 제공합니다:
- **2027 티오 · 통근 조회**: 기준 주소와 필터 기준 직선거리·자동차·대중교통 소요시간 및 2027 티오 조회
- **복무지 경쟁률 · 스택 분석**: 접수년도·회차별 1·2지망 경쟁률, 내 스택 기준 당첨 확률(`myStackOdds`), 기관 클릭 시 역대 경쟁률·복무분야 상세 모달 표시

### `GET /api/sigungus`
전국 14개 관할청을 조회하여 광역 구분(`regions`)과 시·군·구 목록(`items`: `code`, `name`, `region`, `subName`)을 반환합니다.

```sh
curl 'http://127.0.0.1:8770/api/sigungus'
```

### `GET /api/search`
내 주소와 시·군·구 코드를 받아 직선거리 상위 N개 기관의 거리·차량·대중교통 정보를 반환합니다.

- `address` (필수): 기준 주소 (예: `서울특별시 강남구 역삼동 736`)
- `sigungu` (필수): 자치구 코드 (예: `11680`)
- `limit` (선택, 기본 `10`): `10`, `20`, `30` 중 하나
- `only2027` (선택, 기본 `true`): `true`이면 2027년 본인선택 티오가 있는 기관만 조회(`/gov/next-mob`), `false`이면 자치구 전체 기관 조회
- `filters` (선택, 쉼표 구분): 해당 배정 제한이 있는 기관을 제외할 공익 유형 목록
  - `mental`: 정신과질환(정공) 제한 기관 제외
  - `spine`: 허리·척추질환(허공) 제한 기관 제외
  - `criminal`: 성범죄 및 수형·범죄경력(범공) 제한 기관 제외
  - `asthma`: 기관지천식 제한 기관 제외
  - `atopy`: 아토피피부염 제한 기관 제외
  - `seizure`: 경련성질환 제한 기관 제외
  - `tattoo`: 문신·자해 제한 기관 제외
  - `no_welfare`: 사회복지시설 전체 제외

```sh
curl -G --data-urlencode 'address=서울특별시 강남구 역삼동 736' 'http://127.0.0.1:8770/api/search?sigungu=11680&limit=10&filters=mental,spine,criminal'
```

응답 형식:

```json
{
  "origin": { "x": 127.034269, "y": 37.499643, "address": "서울 강남구 역삼동 736" },
  "items": [
    {
      "institutionCode": 40002830,
      "name": "기관명",
      "type": "공공단체",
      "address": "서울특별시 강남구 ...",
      "workplaceNote": "근무지 : ...",
      "phone": "02-...",
      "distanceM": 520,
      "car": { "minutes": 4.2, "km": 1.15 },
      "transit": { "minutes": 18.5, "fare": 1500, "transfers": 0, "mode": "BUS" },
      "restrictions": ["활동성 폐결핵"],
      "quota2027": 5,
      "slots2027": [
        { "startDate": "2027-01-14", "vacancy": 2, "budae": "육군훈련소" }
      ]
    }
  ],
  "skipped": 2,
  "filteredOut": 11,
  "total": 13,
  "only2027": true,
  "quota2027Known": true
}
```

### `GET /api/competition`
선택한 시·군·구와 접수년도·회차의 복무지별 경쟁률, 스택 분포(`first3..first0`, `second3..second0`), 내 스택 당첨 확률을 반환합니다.

- `sigungu` (필수): 시·군·구 코드
- `year` (선택, 기본 `2026`): `2021`~`2026` (접수년도, 예: `2026`은 2027 소집)
- `round` (선택, 기본 `1`): `1`(재학생입영원) 또는 `2`(본인선택)
- `filters` (선택, 쉼표 구분): `/api/search`와 동일한 공익 유형 제외 필터
- `myStack` (선택): `0`, `1`, `2`, `3`(`3스택+`) 중 하나
- `address` (선택): 기준 주소 입력 시 직선거리(`distanceM`) 계산 포함

```sh
curl 'http://127.0.0.1:8770/api/competition?sigungu=11680&year=2026&round=1&myStack=1'
```

### `GET /api/institution-history`
기관 코드 기준 역대 경쟁률 및 연도별 복무분야 정원 계획을 반환합니다.

- `code` (필수): 기관 코드 (예: `40002830`)

```sh
curl 'http://127.0.0.1:8770/api/institution-history?code=40002830'
```

## Kakao REST API 키 설정

지오코딩(`dapi.kakao.com/v2/local/search/address.json`)과 대중교통 경로(`dapi.kakao.com/v2/routing/publictraffic`) 조회에 Kakao REST API 키가 사용됩니다.

1. 환경변수 `KAKAO_REST_KEY`로 전달:
   ```sh
   KAKAO_REST_KEY="여기에_키_입력" cargo run --release
   ```
2. 또는 `~/.config/gongikmap/secrets.env` 파일에 `KEY=VALUE` 형식으로 저장:
   ```env
   KAKAO_REST_KEY=여기에_키_입력
   ```

키가 없는 경우에도 요청은 실패하지 않습니다. 지오코딩은 프록시(`k-skill-proxy.nomadamas.org`)로 폴백되고, 대중교통은 `transit: null`, `transitReason: "transit_key_missing"`을 반환합니다. 키 값은 서버 로그나 응답에 절대 출력되지 않습니다.

## 쿼터 및 동작 참고

- **차량·대중교통 경로 조회**: 자치구 전체 기관이 아니라 **직선거리 상위 `limit`(10/20/30)개 기관에 대해서만** 자동차·대중교통 경로를 조회합니다.
- **인메모리 지오코딩 메모이즈**: 동일 프로세스 실행 중 주소별 지오코딩 결과만 메모리에 보관하며 디스크에는 아무것도 저장하지 않습니다.
- **공익모아 기관 목록**: API 제한(`pageSize <= 30`)에 맞춰 `pageSize=30`으로 페이지네이션 조회합니다.

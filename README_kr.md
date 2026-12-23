<div align="center">

```text
 ██╗  ██╗ █████╗ ███████╗███████╗
 ╚██╗██╔╝██╔══██╗╚══███╔╝╚══███╔╝
  ╚███╔╝ ███████║  ███╔╝   ███╔╝ 
  ██╔██╗ ██╔══██║ ███╔╝   ███╔╝  
 ██╔╝ ██╗██║  ██║███████╗███████╗
 ╚═╝  ╚═╝╚═╝  ╚═╝╚══════╝╚══════╝
```

# Xazz

**안전한 파인튜닝 데이터 준비, 추론 게이트, 정적 보안 가드레일을 하나의 컴파일된 스크립트로 통합한 Rust 기반 AI 파이프라인 거버넌스 레이어.**

*겉으로는 스크립트, 핵심은 컴파일러, 실행 전에는 가드레일*

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)
[![Language: .xzz](https://img.shields.io/badge/Language-.xzz-orange.svg)]()
[![Backend: Polars](https://img.shields.io/badge/Backend-Polars-red.svg)]()
[![DL Engine: Burn](https://img.shields.io/badge/DL%20Engine-Burn-purple.svg)]()
[![Version: v0.4.1](https://img.shields.io/badge/Version-v0.4.1-green.svg)](https://github.com/x1zzdev/Xazz/releases)
[![CI](https://github.com/x1zzdev/Xazz/actions/workflows/ci.yml/badge.svg)](https://github.com/x1zzdev/Xazz/actions/workflows/ci.yml)

[English](README.md) · [한국어](README_kr.md) · [日本語](README_ja.md) · [简体中文](README_zh.md)

## 이게 어떻게 생겼나

```xzz
type Air = {
  observed_at: string,
  district: string,
  pm25: Option<float>,      // null은 런타임 변수가 아니라 타입의 일부
  temperature_c: float,
}

v raw     = load("data/seoul_air.csv") :: Air
v clean   = raw |> fillNull("pm25", strategy: "mean")
v grouped = clean |> filter(col("pm25") > 20.0) |> groupBy("district") |> mean("pm25")
v noised  = grouped |> withDp(epsilon: 0.5, mechanism: gaussian,
                              sensitivity: 2.0, delta: 0.00001)
v bars    = noised |> chart { type: bar, x: district, y: pm25, title: "PM2.5 by district" }
```

```console
$ xazz run report.xzz
[xazz] static guardrail: xazz-builtin-pii — policy check passed — no violations
[xazz] DP applied: gaussian (ε=0.5, δ=1.00e-5, Δf=2, noise parameter=19.3792) — columns ["pm25"] | budget ε 0.50/10.00 · δ 1.00e-5/1.00e-4
[xazz] Pipeline #4 'noised' done: 5 × 2
[xazz] 📊 chart generated HTML: bars_chart.html
```

실행 전후로 네 가지가 함께 일어납니다:

- **컴파일 타임 타입** — `pm25`는 `Option<float>`라 `fillNull` 대상이 검사됩니다. non-optional 컬럼을 넣으면 실행 전에 `line:col` 오류로 끝나고, 학습 중간의 NaN이 되지 않습니다.
- **정책 게이트** — 같은 스크립트를 먼저 스캔해 직접 식별자 노출, PII/시크릿 리터럴, DP 없는 민감 집계를 fail-closed로 차단합니다.
- **프라이버시 예산** — `withDp`가 테넌트별 ε/δ 원장에 청구하고(basic / Rényi / zCDP 조합), 설정한 쿼리별 상한을 넘으면 거부합니다.
- **감사 체인** — 실행마다 SHA-256 해시가 이어지고, `GET /security/audit/chain`이 체인과 깨진 레코드를 알려줍니다.

벤치마크는 파이프라인 실행 시간만 측정하고 프로비넌스가 기록된 단일 호스트 값입니다: **228K / 912K / 409만 행에서 pandas 대비 2.04× / 3.84× / 2.14×**, 피크 RSS 405 MB vs 635 MB. [직접 재현](benches/run_readme_benchmark.py) · [하지 *않은* 것](#한계--비목표).

<img src="docs/assets/ide_run_result.png" alt="Xazz Visual IDE — xazz-server에 대해 실제로 실행된 Full Run: 노드 캔버스, 생성된 .xzz 소스, 실행 영수증" width="100%">

**↑ Visual IDE가 파이프라인을 엔드투엔드로 실행한 실제 화면: 노드 캔버스, 생성된 `.xzz`, 학습 지표, SHA-256 실행 영수증.**

</div>

---

## 왜 Xazz인가?

스택에서 Xazz의 위치는 의도적입니다: **AI 엔진은 점점 commodity화(하드웨어·커널)되어 가지만, 거버넌스는 그렇지 않습니다.** Burn이 임베디드 추론 + LoRA/QLoRA 파인튜닝 엔진으로 재포지셔닝됨에 따라, Xazz는 그 위 레이어에 집중합니다 — 원시 파이프라인을 감사 가능하고 정책에 의해 통제되는 AI 연산으로 바꾸는 것. 언어는 그 거버넌스를 실행 가능하게 만드는 수단이지, Python을 대체하거나 엔진과 경쟁하기 위한 것이 아닙니다.

파이썬은 AI 프로토타이핑의 표준입니다 — 하지만 파이프라인 규모가 커지면 세 가지 구조적 비용이 반복적으로 나타납니다.

| 파이썬의 문제 | 대가 | Xazz의 해답 |
| :--- | :--- | :--- |
| 타입 오류와 NaN이 **런타임에** 크래시 — 흔히 학습 도중에 | 낭비된 GPU 사이클, 재배정되는 클러스터, 새벽 디버깅 | **컴파일 타임 널·타입 안전성** (`Option<T>`) — 실행 전에 행:열 단위 진단으로 오류 표면화 |
| 데이터가 **언어 경계**를 넘을 때마다 (pandas → NumPy → PyTorch) | 경계마다 반복되는 메모리 복사 | **직접 버퍼 텐서** — 하나의 Rust 프로세스가 Arrow 버퍼를 직접 읽고, 남는 복사(f64→f32, columnar→row-major, host→device)는 메모리 모델로 명시 |
| 파이프라인 어디에도 보안·프라이버시 계층이 없음 | 개인정보 유출, 감사 증적 부재, 규제 대응 불가 | **Policy-as-Code 가드레일, 차등 프라이버시, SHA-256 감사 로그** — 언어 런타임에 내장 |

Xazz는 기존 라이브러리의 래퍼가 아닙니다. 파서, AST, 정적 타입 검사기, **Typed IR**, lowering, 딥러닝 컴파일 엔진을 모두 Rust로 직접 설계·구현했기 때문에, 단일 `.xzz` 스크립트만으로 CSV에서 학습된 모델까지 전 경로를 제어합니다. `.xzz`는 **Typed IR을 한 번** 컴파일하고, 런타임은 그 IR을 **한 번** 소비합니다 (소스를 다시 파싱해 raw AST를 Polars/Burn에 직접 해석하던 이중 해석 제거).

### 왜 DuckDB / Polars 대신 DSL인가?

"이건 문법만 얹은 Polars/DuckDB 아닌가?"라는 반문은 자연스럽습니다. 차이는 *언어가 무엇을 책임지는가*입니다. DuckDB와 Polars는 뛰어난 **실행 엔진**이고, Xazz는 Polars 위에서 실행됩니다. 다만 그 엔진들만으로는 파이프라인이 *실행돼도 되는지*를 판단하지 않습니다 — 타입·널 정확성, 개인정보·시크릿 노출, 차등 프라이버시 예산, 감사 가능한 기록은 보통 각 엔진 주변에 애플리케이션 접착 코드로 매번 다르게 재구현하게 됩니다. Xazz는 그 게이트들을 컴파일된 파이프라인의 일부로 만들고, 단 한 행도 읽기 전에 Typed IR에 대한 정적 패스 한 번으로 강제합니다. 단순히 빠른 SQL/DataFrame 실행이 필요하면 DuckDB·Polars가 정답입니다. Xazz는 파이프라인 자체가 컴파일·통제·감사되어야 하는 경우를 겨냥합니다.

<div align="center">
<img src="docs/figures/pipeline-flow-kr.svg" alt="Xazz 엔드투엔드 파이프라인: 컴파일 단계(렉서, 파서, 타입 검사, 가드레일, Typed IR, 프로세스 격리)와 실행 단계(Polars, DP 노이즈, 텐서 브리지, 학습, 결과, 감사 로그)" width="94%">
</div>

---

## 빠른 시작

### Option A — 사전 빌드 릴리스 (권장)

1. [Releases](https://github.com/x1zzdev/Xazz/releases)에서 플랫폼에 맞는 아카이브를 다운로드합니다:

   | 플랫폼 | 아카이브 |
   |--------|---------|
   | Windows x64 | `xazz-<version>-windows-x64.zip` |
   | Linux x64 | `xazz-<version>-linux-x64.tar.gz` |
   | macOS arm64 | `xazz-<version>-macos-arm64.tar.gz` |

2. 압축을 풀고 디렉토리를 `PATH`에 추가합니다.

   > **주의:** `xazz`, `xazz-runner`, `xazz-exec`는 반드시 같은 디렉토리에 있어야 합니다 — `xazz run`은 `xazz-runner`를 프로세스 격리 서브프로세스로 스폰하고, 러너가 같은 디렉토리의 `xazz-exec`를 실행합니다 (실행 타임아웃 포함. 이는 격리이지 OS 샌드박스가 아닙니다).
   >
   > **서명되지 않은 바이너리.** 아카이브는 코드 서명/노터라이즈가 되어 있지 않습니다. macOS에서 Gatekeeper가 차단하면 `xattr -dr com.apple.quarantine xazz/`를 실행하거나 시스템 설정 → 개인정보 보호 및 보안에서 허용하세요. Windows에서는 SmartScreen이 **추가 정보 → 실행**을 물을 수 있습니다.

3. 확인:

   ```bash
   xazz --help
   ```

   CLI 출력은 기본 영어입니다. 한국어 진단을 보려면 `XAZZ_LANG=ko` 를 설정하세요.

### Option B — 소스에서 빌드

Rust stable 툴체인이 필요합니다.

```bash
git clone https://github.com/x1zzdev/Xazz.git
cd Xazz
cargo build --release -p xazz -p xazz-runner -p xazz-exec
# 세 바이너리 모두 target/release/에 생성됩니다
```

### Option C — Docker 브라우저 데모

가장 빠른 경로(빌드 없음, 공개 멀티아키 이미지):

```bash
docker run --rm -p 8005:8005 -v xazz-data:/data ghcr.io/x1zzdev/xazz:0.4.1
# 브라우저에서 http://127.0.0.1:8005
```

또는 저장소를 클론한 뒤 루트에서 `docker compose up`을 실행하면 `xazz:local`을 빌드합니다(Rust 전체 빌드라 느립니다). IDE에는 합성 공기질 샘플이 포함됩니다. Monitor의 **Check safe example / Check unsafe example** 버튼은 정적 정책 검사만 수행하며 코드를 실행하지 않습니다. Full Run은 현재 파이프라인을 실제로 실행하므로 별도 확인이 필요합니다. 두 경로 모두 실행 기록, 감사 기록, 업로드, 산출물에 Docker 관리형 `xazz-data` 볼륨을 사용합니다. **기존 `./data` 사용자는 볼륨을 바꾸기 전에 [이전 절차](docs/DOCKER.md#upgrading-from-the-earlier-data-bind-mount)를 따르세요.**

### 첫 파이프라인 (60초)

```bash
xazz new my-project    # 프로젝트 + 샘플 CSV 생성
cd my-project
xazz import data/sample.csv   # 스키마 자동 추론 → main.xzz에 타입 블록 기록
xazz run main.xzz      # 컴파일 + 실행
xazz run main.xzz --opt  # 선택: Typed IR 최적화 패스 활성화
```

이게 전부입니다. `xazz import`는 CSV(EUC-KR/CP949 자동 감지)를 읽고, 컬럼 타입을 추론해 스키마 선언을 생성합니다. 구분자가 다르면 `--delimiter ';'`(ASCII 문자 하나)를, 첫 행이 헤더가 아니라 데이터면 `--no-header`를 넘기면 컬럼이 `column_1..N`으로 생성됩니다.

`--opt`는 실행 전에 Typed IR 최적화 패스(예: 필터 재정렬)를 켭니다 — 파이프라인 의미는 그대로 유지되며, 미적용 경로와의 동등성이 테스트로 검증됩니다.

---

## 30줄로 보는 언어

**시나리오:** 공기질 CSV를 로드하고, 널 안전한 Polars 전처리로 정리한 뒤, 직접 버퍼 텐서 변환으로 딥러닝 모델을 학습합니다.

### Python (pandas + PyTorch)

```python
import pandas as pd
import torch
import torch.nn as nn

# 1. 전처리 (정적 검사 없음 — NaN 위험은 런타임까지 살아있음)
df = pd.read_csv("air_data.csv")
df["pm10"] = df["pm10"].fillna(df["pm10"].mean())
X = torch.tensor(df[["temp", "humidity"]].values, dtype=torch.float32)
y = torch.tensor(df[["pm10"]].values, dtype=torch.float32)

# 2. PyTorch 모델 & 학습 (메모리 복사 + 장황한 보일러플레이트)
class Predictor(nn.Module):
    def __init__(self):
        super().__init__()
        self.net = nn.Sequential(nn.Linear(2, 64), nn.ReLU(), nn.Linear(64, 1))
    def forward(self, x): return self.net(x)

model = Predictor()
optimizer = torch.optim.Adam(model.parameters(), lr=0.01)
criterion = nn.MSELoss()
# ... (수동 학습 루프 필요)
```

### Xazz (.xzz)

```xzz
// 1. 스키마 선언 (컴파일 타임 널 안전성)
type AirData = {
    station:  string,
    temp:     float,
    humidity: float,
    pm10:     Option<float>,
}

// 2. Polars 기반 초고속 Lazy 전처리
v dataset = load("air_data.csv") :: AirData
    |> fillNull("pm10", strategy: "mean")
    |> select(["station", "temp", "humidity", "pm10"])

// 3. 선언적 Burn 딥러닝 모델
model AirPredictor {
    Dense(64) -> ReLU() -> Dense(1)
}

// 4. 하나로 통합된 파이프라인: 학습 → 예측 → 시각화
v trained = dataset
    |> train(AirPredictor, target: "pm10", epochs: 10)

v prediction = dataset
    |> predict(trained, as: "pm10_pred")
    |> chart {
        type:  line,
        x:     station,
        y:     pm10_pred,
        title: "PM10 예측",
    }
```

| | Python (pandas + PyTorch) | Xazz (.xzz) |
|---|---|---|
| 파이프라인 범위 | 분리됨 — pandas와 PyTorch를 수작업으로 연결 | 통합 엔드투엔드 DSL (전처리 → 딥러닝) |
| 텐서 변환 | 경계마다 메모리 복사 오버헤드 | 직접 Arrow 버퍼 전달 — 남는 복사는 메모리 모델로 명시 |
| 타입 & 널 안전 | 런타임 예외 (NaN / TypeError) | 컴파일 타임 정적 가드 (`Option<T>`) |
| 모델 보일러플레이트 | 수동 텐서 레이아웃 & 차원 배선 | 특성 차원 & 손실 함수 자동 추론 |

---

## 실제로 실행됩니다

아래 이미지는 모두 이 저장소에서 캡처했습니다: `target/release`의 바이너리, `demo/`의 데모, `visual-ide/`의 IDE, 동봉된 서울시 공기질 샘플 데이터.

**정적 분석이 실행 전에 오타를 잡아냅니다** — did-you-mean 제안과 행:열 진단과 함께:

<img src="docs/assets/demo_check.png" alt="xazz check 출력: 'temperture_c' 컬럼이 스키마에 없음 — col(temperature_c)을 의도하셨습니까?" width="80%">

**Polars 전처리 + HTML 차트 렌더링** (`demo/preprocess_chart.xzz`):

<img src="docs/assets/demo_preprocess.png" alt="xazz run demo/preprocess_chart.xzz — 렉서, 파서, 4개 파이프라인, 차트 출력, 결과 테이블" width="80%">

**Burn 딥러닝 학습** (`demo/deep_learning.xzz`) — 모델 선언이 Burn 레이어로 컴파일되고, 실제 에포크 손실이 기록되며, 체크포인트가 저장됩니다:

<img src="docs/assets/demo_training.png" alt="xazz run demo/deep_learning.xzz — AirPredictor가 Burn으로 컴파일, 5 에포크 학습, 체크포인트 저장" width="80%">

**차등 프라이버시 노이즈 주입** (`demo/dp.xzz`) — 명시적 엡실론 예산과 함께 라플라스 메커니즘이 적용됩니다:

<img src="docs/assets/demo_dp.png" alt="xazz run demo/dp.xzz — DP 적용: laplace, epsilon=1, 예산 1.00/10.00" width="80%">

**Visual IDE** — SHA-256 코드 해시가 찍힌 실행 영수증, 실제 학습 손실, DP 예산 모니터링:

<div align="center">
<img src="docs/assets/ide_monitor_ko.png" alt="Visual IDE 모니터(한국어): Burn 학습 손실, 차등 프라이버시 예산(엡실론 소모), Policy-as-Code 가드레일 패널" width="94%">
</div>

---

## 아키텍처

Xazz는 모듈화된 Rust 워크스페이스입니다. CLI는 2–5 MB 경량 바이너리를 유지하고, 무거운 엔진은 `xazz-runner` 서브프로세스 경계 뒤에 격리됩니다.

<div align="center">
<img src="docs/figures/workspace-stack-kr.svg" alt="Xazz 워크스페이스 스택: 개발자 서피스(Visual IDE, CLI, REST API) → 툴체인(xazz-core, xazz-compiler, xazz-exec, xazz-runner, xazz-server) → 엔진(Polars, Burn, Tokio/Axum, sLM)" width="94%">
</div>

| 크레이트 | 역할 |
| :--- | :--- |
| **`xazz`** | CLI 진입점 (`run`, `check`, `import`, `emit`, `policy`, `sde`, `new`) |
| **`xazz-core`** | AST, 토큰, 에러, **Typed IR** (`ir`), 공통 타입 |
| **`xazz-compiler`** | 렉서 → 파서 → AST → **정적 분석 → Typed IR** → 최적화 → emit |
| **`xazz-exec`** | Typed IR 소비 런타임: `lower`(DataOp→Polars), `dl`(Burn), `dp`, `chart` |
| **`xazz-runner`** | 프로세스 격리 서브프로세스 브리지 (IPC) + 실행 타임아웃 |
| **`xazz-server`** | Axum REST API, SHA-256 감사 로그, sLM 보정 연동, IDE 서빙 |

심층 내용은 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)와 [docs/WORKSPACE.md](docs/WORKSPACE.md)에 정리되어 있습니다. 용어는 [용어집](docs/GLOSSARY.md)을 참고하세요.

---

## 성능

동일한 4단계 파이프라인(널 제거 → 이중 필터 → 그룹 집계 → fill + count)을 실제 서울시 공기질 데이터(2008–2026, 원본 8개 파일)에 대해 pandas 3.0.6과 Xazz로 실행했습니다. 워밍업 1회 후 3회 측정의 중앙값이며, 각 엔진이 보고하는 내부 파이프라인 시간 기준입니다.

<div align="center">
<img src="docs/assets/benchmark_chart.png" alt="벤치마크: 228K/912K/409만 행에서의 지연 시간 스케일링과 속도 향상 — pandas 대비 2.04배, 3.84배, 2.14배" width="94%">
</div>

- **모든 규모에서 더 빠름**: 228K 행에서 pandas 대비 2.04배(76 ms vs 155 ms), 912K 행에서 3.84배(143 ms vs 548 ms), 409만 행에서 2.14배(1,148 ms vs 2,457 ms) — 모든 규모에서 피크 RSS도 더 낮습니다(409만 행 기준 405 MB vs 635 MB). 격차는 912K 행에서 가장 크고 409만 행에서 다시 좁혀집니다.
- 양쪽 모두 **파이프라인 실행 시간만** 측정합니다 — Python 인터프리터 부팅(~0.3–0.7초)은 pandas에서 제외하고, Xazz는 자체 `[xazz:timing]` 파이프라인 마커를 보고하므로 공정한 비교입니다. 피크 RSS는 두 엔진 모두 프로세스 트리 기준으로 측정합니다.
- 성능의 원천은 Apache Arrow 컬럼형 메모리 + Polars LazyFrame 쿼리 최적화 + 멀티스레드 네이티브 실행입니다.
- **Out-of-core 실행:** `load()`가 이제 lazy 스캔(`scan_csv`/`scan_parquet`/`scan_ipc`)을 반환하므로, 소스는 최종 collect 전까지 디스크에 남아 있습니다 — 앞단에서 파일 전체를 메모리에 올리지 않습니다. 매우 큰 워크로드에서는 `XAZZ_STREAMING=1`을 설정해 Polars 스트리밍 엔진으로 collect하세요(미지원 플랜은 자동으로 인메모리로 폴백). [docs/ROADMAP.md](docs/ROADMAP.md) Track A2 참고.
- 정직한 주석: Polars의 멀티스레딩은 지연 시간을 줄이는 대신 더 높은 피크 RSS를 치른다는 트레이드오프가 있습니다. 벤치마크 데이터 자체는 커밋되어 있지 않습니다(서울시 공기질 원본에서 생성).

**측정 프로비넌스.** 2026-10-13에 Windows 11 호스트 한 대에서 측정했습니다: Intel Core Ultra 9 185H(물리 16 / 논리 22코어), RAM 63.5 GiB, Python 3.12.12, pandas 3.0.6, NumPy 2.5.3, 커밋 `f1e55cb`의 release 빌드. 호스트 사양·라이브러리 버전·바이너리 SHA-256·입력 파일 해시는 `benches/benchmark_results.json`의 `provenance` 블록에 기록돼 있고, `benches/results/windows-cpu-readme-2026-10-13.verification.json`은 같은 실행을 행 단위로 다시 대조한 독립 검증 보고서입니다. 이 수치는 이전의 0.76배/1.44배/1.30배를 대체합니다. 이전 값은 사양이 기록되지 않은 다른 호스트에서 `load()`가 lazy 스캔이 되기 전 런타임으로 측정한 것이며, 입력 데이터와 파이프라인은 같습니다. 직접 재현해 볼 수 있습니다:

```bash
git lfs pull                                    # examples/data 가져오기 (Git LFS)
python benches/make_scale_data.py               # examples/data에서 스케일 데이터셋 생성
python benches/run_readme_benchmark.py          # pandas vs xazz, 3회 중앙값
python benches/render_benchmark_chart.py        # 위 차트 재생성

# 선택: 200M행 규모 (out-of-core + streaming)
python benches/make_scale_data.py --xlarge      # ~200M 행, 수 GB
python benches/run_readme_benchmark.py --xlarge
```

### 속도의 근원

<div align="center">
<img src="docs/figures/zero-copy-kr.svg" alt="직접 버퍼 텐서 전달: pandas→PyTorch는 언어 경계 2개를 넘으며 3회 복사, Xazz는 공유 Arrow 버퍼를 직접 읽고 남는 복사 경계를 명시" width="94%">
</div>

<div align="center">
<img src="docs/figures/compile-time-safety-kr.svg" alt="파이썬: 30 에포크쯤 크래시로 GPU 시간 소진, Xazz: GPU 접촉 전에 수 밀리초 만에 컴파일 오류" width="94%">
</div>

---

## 보안 & 프라이버시

**Policy-as-Code 가드레일**은 실행 *이전에* 파이프라인을 검사합니다 — 개인정보 패턴(주민번호, 전화번호, Luhn 검증 카드번호), 시크릿, 커스텀 규칙. 위반은 구조화된 JSON 리포트와 함께 차단되며, 선택적 로컬 sLM 훅(Ollama, 예: Qwen2.5-Coder)이 안전한 코드 수정을 제안합니다 — 제안은 채택 전에 동일한 정책 엔진으로 재검증되며, 기본 구성에서 코드는 기기를 떠나지 않습니다. 자세한 내용은 [docs/SECURITY_GUARDRAIL.md](docs/SECURITY_GUARDRAIL.md).

**차등 프라이버시** — 라플라스/가우시안 메커니즘, 세션별 ε **및 δ** 조성 회계(composition accounting). 각 쿼리는 `(εᵢ, δᵢ)`를 기록하고 `PrivacyBudget`이 `Σεᵢ`·`Σδᵢ` 를 누적하며, 어느 쪽 예산을 초과할 쿼리는 거부됩니다. 예산 소모는 IDE 모니터에서 확인할 수 있습니다. 상세: [docs/design/dp-spec.md](docs/design/dp-spec.md).

**SHA-256 append-only 감사 로그** — 모든 연산이 해시되어 체인으로 연결됩니다. `xazz-server` API(`/security/audit`, `/security/verify`)로 변조 여부를 검증할 수 있습니다.

**GenAI 거버넌스 방향 (Track F)** — 추론과 LoRA/QLoRA 파인튜닝이 임베디드화(burn-engine)되면서, Xazz는 동일한 3-게이트를 GenAI로 확장합니다: 프롬프트 리터럴의 컴파일 타임 입력 게이트, LLM 응답의 런타임 출력 재스캔, 그리고 학습 데이터가 엔진에 도달하기 전의 파인튜닝 데이터 정화(PII / 중복 / 편향). 상세: [docs/ROADMAP.md](docs/ROADMAP.md) Track F.

| 계층 | 메커니즘 | 상태 |
|---|---|---|
| 정적 가드레일 | 개인정보/시크릿 탐지, 실행 차단, `--fix` 제안 | Stable |
| 차등 프라이버시 | 라플라스 / 가우시안, 세션별 ε·δ 조성 회계, IDE 모니터 | Stable |
| 감사 인프라 | SHA-256 해시 체인, append-only, API 검증 | Stable |
| sLM 자동 보정 | 로컬 Ollama 모델 훅 (Qwen2.5-Coder), 결정적 폴백 | Preview |

---

## 기능

| 기능 | 설명 | 상태 |
|---------|-------------|--------|
| `xazz run` | `.xzz` 파이프라인 컴파일·실행 (`--json` 기계 판독 결과, `--opt` Typed IR 최적화 패스) | Stable |
| `xazz check` | 정적 의미 분석 — 미선언 변수/컬럼, 중복 선언, 잘못된 cast, did-you-mean 제안, 행:열 단위 진단 | Stable |
| `xazz import` | CSV 스키마 자동 추론 → 타입 블록 생성 (EUC-KR/CP949, Parquet, Arrow; CSV `--delimiter`/`--no-header`) | Stable |
| `import "mod.xzz"` | 모듈 시스템 — `type`/`model`/`v` 파이프라인을 파일 간 공유 (사이클 fail-closed) | Stable |
| `import "std/..."` | 내장 표준 라이브러리 — 재사용 스키마(`std/common`)와 모델(`std/math`, `std/models`) | Stable |
| `xazz-lsp` | 언어 서버 — `xazz check` 진단 + 심볼 테이블 기반 hover/go-to-def/rename (Track B3) | Stable |
| VS Code 확장 | `vscode-xazz/` — LSP 클라이언트, Run/Check 명령, 문법 강조 (Track E1) | Preview |
| Docker 이미지 | `Dockerfile` + `docker-compose.yml` — server + runner + exec + IDE, `/data` 마운트; 포트/볼륨/권한은 [`docs/DOCKER.md`](docs/DOCKER.md); 공개 멀티아키 GHCR 이미지(`0.4.1`, `latest`), linux/amd64 스모크 완료 (Track E2, #176) | Preview |
| CI action | `.github/actions/xazz` composite action + policy-gate 워크플로 (Track E3) | Preview |
| `xazz new` | 샘플 CSV + 실행 가능한 예제가 포함된 프로젝트 생성 | Stable |
| `xazz emit rust` | `.xzz` → Rust 소스 변환 (Polars LazyFrame + Burn) | Stable |
| `xazz policy` | Policy-as-Code 가드레일 — 실행 전 개인정보·시크릿 유출 차단 | Stable |
| `model {}` + `train()` | Burn 딥러닝 모델 선언·학습 (Adam + MSE, 검증 분할, 조기 종료, `metric:` 선택 및 `sort:`/`tiebreak:`/`top:` 리포트 정렬 하이퍼파라미터 스윕, 체크포인트) | Stable |
| `withDp(epsilon:)` | 차등 프라이버시 노이즈 (laplace / gaussian) + 예산 추적 | Stable |
| 내장 `chart {}` | 결과를 bar / line / pie / scatter로 렌더링 (HTML) | Stable |
| `load()` + `save()` | 컬럼 소스(`.parquet`/`.arrow`) 확장자 자동 감지; `sep:`/`header:` CSV 옵션; CSV/Parquet/Arrow 아티팩트 저장 | Stable |
| DuckDB 커넥터 | `load("duckdb://...?sql=...")` — 인메모리·파일 DuckDB를 파이프라인 소스로 사용, 번들(시스템 설치 불필요), 한계는 [`docs/CONNECTORS.md`](docs/CONNECTORS.md) (Track A3) | Stable |
| PostgreSQL 커넥터 | `load("postgres://...?sql=...")` — PostgreSQL 쿼리를 파이프라인 소스로 사용, 암호화되지 않는 `NoTls` TCP, [`docs/CONNECTORS.md`](docs/CONNECTORS.md) 참고 (Track A3) | Stable |
| `Option<T>` 타입 시스템 | 널 안전 컬럼 선언 — non-nullable 컬럼에 `fillNull`은 컴파일 오류 | Stable |
| 34 파이프라인 연산자 | `filter`, `groupBy`, `agg([...])`, `join`, `withColumn`, `cast`, `sample`, `median`, `std`, `skew`, `kurtosis`, `quantile`, `corr`, `histogram`, `outlierIqr`, `scale`, … | Stable |
| Visual IDE | 노드 기반 파이프라인 편집기 + 모니터, `xazz-server`가 서빙 | Stable |
| 런 히스토리 | SQLite 영속 런 레코드 — `GET /runs`, `GET /runs/:id` (Track C1) | Stable |
| 인증 & 멀티테넌시 | `XAZZ_SERVER_TOKEN` / `XAZZ_TENANT_TOKENS` + `X-Xazz-Tenant`; 위임 정책 변경용 `XAZZ_ADMIN_TOKEN` + `X-Xazz-Actor` (`XAZZ_ADMIN_ACTORS=token:actor`로 actor 고정 시 `X-Xazz-Actor`를 무시하므로 CLI `--actor`는 무효) — 테넌트별 런 히스토리·감사 (Track C2) | Stable |
| 서버 설정 | `xazz-server` 환경변수 — 인증, DP 예산, 정책 이력 보존, 바인드/경로 — [`docs/SERVER.md`](docs/SERVER.md) (Track C2) | Stable |
| 파이프라인 카탈로그 | `POST /catalog` — Typed IR 기반 파이프라인 카탈로그 + 컬럼 계보 (Track C3) | Stable |
| Python 바인딩 | Python에서 `xazz.check/run/policy` — CLI와 동일한 진단 (Track C4) | Stable |
| `xazz sde` | 합성 데이터 생성 엔진 | Stable |
| `xazz registry` | 정책 팩(`xazz.policy.json`)·stdlib 모듈(`std/`) 조회/설치 — 오프라인; `registry deploy`/`registry undeploy`가 서버로 테넌트 팩 배포/제거 (Track E4/C2) | Stable |
| `xazz policy-status` / `xazz policy-ttl` | 실행 중인 서버에서 테넌트 정책 상태 조회(`history`/`ttl`/`ttl-history`)와 정책 이력 보존 윈도 override 설정/해제 (`--json`/`--cursor`/`--actor`) (Track C2) | Stable |
| `xazz dp window` / `xazz dp budget` / `xazz dp reset` | 실행 중인 서버에서 테넌트 DP 예산 윈도 override 조회/변경 — `window set`/`clear`/`history` (`--window-secs`/`--json`/`--cursor`/`--limit`/`--actor`), 현재 소비/잔량 조회 (`dp budget`), 원장 초기화·actor 감사 (`dp reset`/`dp reset-history`, 둘 다 커서 페이지네이션; `dp stale-settle-history`는 청구됐지만 해제되지 않은 stale 정산을 페이지 조회) (Track C2) | Stable |
| `xazz sanitize` | 파인튜닝 데이터 정화 — PII 스캔, 중복·편향 검사 (Track F3) | Stable |
| 모델 프로비넌스 | 정책 레지스트리 게이트 — `hf://` 모델 참조, 라이선스·미검증 웨이트 차단 (Track F5) | Stable |

> **`--tenant` 주의.** 위 테넌트 범위 명령(`xazz registry`, `xazz policy-status`, `xazz policy-ttl`, `xazz dp`)은 `--tenant`를 받지만, 서버가 단일 토큰 모드(`XAZZ_SERVER_TOKEN`)로 실행되면 `X-Xazz-Tenant`를 무시하고 빈 테넌트에서 동작합니다 — 따라서 `--tenant`는 허용되지만 효과가 없습니다. 이 플래그는 전방 호환성을 위해 계속 허용됩니다; [docs/SERVER.md](docs/SERVER.md) 참고.

> **`scale` 주의.** `scale("col", method: "zscore")`는 **표본**표준편차(ddof=1)로 표준화합니다 — `std()` 연산자 및 DL 학습 경로의 특성 표준화와 같은 규약입니다. scikit-learn의 `StandardScaler`는 모집단표준편차(ddof=0)를 쓰므로 spread가 `sqrt(n / (n − 1))` 배만큼 다릅니다. `minmax`·`robust`는 영향받지 않습니다. 기본값은 컬럼을 in-place 교체하며, `as: "새컬럼"`을 주면 스케일 결과를 새 컬럼에 쓰고 원본을 유지합니다(예: `scale("pm10", method: "zscore", as: "pm10_z")`).

> **`fillNull` 전략 주의.** `fillNull("col", strategy: ...)`는 `zero`와 리터럴 채우기 외에 `mean`, `median`, `mode`(최빈값), `ffill`(직전 비널 값 이월) 전략을 지원합니다.

---

## 한계 & 비목표

Xazz는 pre-1.0입니다. 설치한 뒤에 알게 되는 것보다, **검증되지 않은 것**을 먼저 밝히는 편이 낫다고 생각합니다. 이 섹션은 릴리스 노트에도 동일하게 반영됩니다.

- **CPU가 기본 경로입니다.** GPU 지원은 선택 사항이고 런타임에 `XAZZ_BACKEND` / `XAZZ_DEVICE`로 선택하며, `.xzz` 파이프라인 실행에 필수가 아닙니다.
  - `burn-wgpu`(크로스 벤더)는 Windows 11 / RTX 4070 Laptop + Intel Arc iGPU에서 실기 acceptance를 통과했습니다(2026-09-25).
  - `burn-cuda`(네이티브 CubeCL) parity는 Windows 11 / RTX 4070(`windows-gnu`, 2026-10-06)에서 통과했습니다. `XAZZ_DEVICE=cuda:*` 종단 CLI 실행은 아직 미검증입니다.
  - ONNX Runtime export/inference는 `windows-msvc`에서 CPU + CUDA 실행 프로바이더 acceptance를 통과했습니다. macOS `coreml`은 대기 중입니다. `ort-sys`는 `*-windows-msvc`용 사전 빌드 바이너리만 제공합니다(Windows GNU 툴체인 실패). [docs/GPU_BACKENDS.md](docs/GPU_BACKENDS.md) 및 [docs/windows-onnx-acceptance-2026-10-06.md](docs/windows-onnx-acceptance-2026-10-06.md) 참고.
- **네이티브 Python 확장은 아직 없습니다.** `import xazz`는 CLI 위의 순수 Python 어댑터이며 PyO3 모듈이 아닙니다 — CLI와 동일한 진단을 돌려주지만 서브프로세스 경계 비용을 지불합니다. PyO3 경로와 NumPy/Pandas → Arrow 핸드오프는 보류 상태입니다. [docs/ROADMAP.md](docs/ROADMAP.md) Track C4 참고.
- **`xazz emit rust`는 참조용 emitter이며 두 번째 런타임이 아닙니다.** 신규 기능은 `xazz-exec`에 먼저 들어가고, 생성된 Rust는 일부 옵션(예: 비순차 `split:`/`time_column:` 검증, 런타임 전용 주석으로만 방출되는 `histogram`/`outlierIqr`)에서 뒤처질 수 있습니다. 정본은 `xazz run`이며, emit 결과는 읽기 좋은 참조 코드로 취급하세요.
- **GHCR 이미지는 공개되어 있지만 `linux/amd64`에서만 스모크했습니다.** `docker pull ghcr.io/x1zzdev/xazz:0.4.1`은 인증 없이 동작하며, 2026-10-30 기록은 Windows 11 한 대의 Docker Desktop에서 health·IDE·정책 검사·Full Run·실행 이력·DP/감사 엔드포인트·볼륨 영속성을 확인한 것입니다. `linux/arm64` 이미지는 빌드·게시만 됐고 arm64 하드웨어에서 실행하지 않았습니다. 이미지는 **서명/노터라이즈되지 않았습니다** — [docs/DOCKER.md](docs/DOCKER.md#release-images-ghcr) 참고.
- **벤치마크는 단일 호스트 측정입니다.** [성능](#성능) 섹션의 수치는 프로비넌스가 기록돼 있지만 Windows 노트북 한 대에서 나온 값입니다. 아직 두 번째 호스트나 Linux/macOS에서 재현하지 않았으므로 비율은 대표값으로 보고 보장으로 읽지 마세요.
- **샌드박스가 아닙니다.** `xazz-runner`는 실행 타임아웃을 동반한 프로세스 격리이지 OS 수준 샌드박스가 아닙니다. Policy-as-Code는 실행 전에 알려진 위험 파이프라인 형태를 차단하며, `PATH` 섀도잉 배포 주의사항은 [docs/SECURITY_GUARDRAIL.md](docs/SECURITY_GUARDRAIL.md)를 참고하세요.

**비목표:** pandas / Polars / DuckDB를 연산 엔진으로 대체하거나, PyTorch를 학습 프레임워크로 대체하거나, GPU 커널 성능으로 경쟁하는 것이 아닙니다. Xazz는 그 엔진들 *위의* 컴파일·거버넌스 계층입니다.

---

## 로드맵

| Phase | 목표 | 상태 |
|-------|------|------|
| Phase 1 — 코어 언어 | DSL 문법, 타입 시스템, 컴파일러 파이프라인 | ✅ 완료 |
| Phase 2 — 실행 계층 | Polars 연동, CLI 도구, 차트 출력 | ✅ 완료 |
| Phase 3 — IDE 통합 | Visual IDE, 그래픽 파이프라인 편집기 | ✅ 완료 |
| Phase 4 — Typed IR & 최적화 | 단일 Typed IR, 이중 해석 제거, IR 최적화(`--opt`) | ✅ 완료 (v0.3.0) |
| Phase 5 — 언어 확장 | 연산자 확장, join 개선, 스키마 진화 | 🚧 진행 중 |
| Phase 5.5 — 데이터 스케일 | 컬럼 소스·아티팩트 출력 (`load`/`save`: Parquet, Arrow) | ✅ save/load (#52) |
| Phase 6 — AI 확장 | GPU 백엔드(burn-cuda / burn-wgpu), 분산 학습, NQP | 🔭 계획 |
| Phase 7 — GenAI 거버넌스 | 프롬프트 입력 게이트, LLM 출력 재스캔, 파인튜닝 데이터 정화 (burn-engine LoRA/QLoRA 연동), 모델 프로비넌스 | 🔭 계획 (Track F) |
| Track G — 커뮤니티 | 다국어 문서 + Discussions, 릴리스·기여 가이드, 로컬 플레이그라운드 | 🚧 진행 중 ([#155](https://github.com/x1zzdev/Xazz/issues/155)) |

**스케일 로드맵:** 데이터 볼륨, 프로그램 규모, 팀/조직 범위, ML 깊이를 확장하는 전체 계획과 항목별 GitHub 이슈·실행 순서는 [docs/ROADMAP.md](docs/ROADMAP.md)에 있습니다.

---

## 기여

Xazz는 오픈소스 프로젝트입니다. 질문과 아이디어는 [Discussions](https://github.com/x1zzdev/Xazz/discussions), 재현 가능한 버그는 [Issues](https://github.com/x1zzdev/Xazz/issues), 코드 기여는 Pull Request로 받습니다. 보안 문제는 [비공개로 제보](https://github.com/x1zzdev/Xazz/security/advisories/new)해 주세요.

로컬 빌드 방법과 기여 가이드는 [CONTRIBUTING.md](CONTRIBUTING.md)에서 확인하세요.

---

## 라이선스

Apache-2.0 — [LICENSE](LICENSE) 참고.  
상용 사용권(제품 키)은 계약의 증거 표식이며 법적으로 강제됩니다 — [docs/design/licensing.md](docs/design/licensing.md) 참고.

---

<div align="center">

**Xazz — 2026**

</div>

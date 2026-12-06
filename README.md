# pipclaw

**화면 구석의 작은 창에 한 줄로 말하면, Claude가 내 PC를 직접 보고 조작해서 일을 끝내 줍니다.**

pipclaw는 [Claude Code](https://docs.anthropic.com/claude-code)를 위한 초경량 PIP(Picture-in-Picture) 런처입니다. 항상 위에 떠 있는 입력 바 하나로 Claude에게 일을 맡기고, Claude Desktop을 열지 않아도 진행 상황과 결과를 바로 확인할 수 있습니다. 보안 승인, 긴급 정지, 화면 제어 도구가 실행 파일 하나에 모두 들어 있습니다.

## 이런 일을 합니다

- 바로 답하기: 번역, 계산, 글쓰기, 설명처럼 아는 것만으로 되는 질문은 도구 없이 즉시 답합니다.
- PC 직접 조작: 내 계정이나 앱, 파일이 필요한 일은 Claude가 화면을 보고 마우스와 키보드로 처리합니다. 예: "캘린더에서 이번 주 일정 정리해줘", "바탕화면 스크린샷을 날짜별 폴더로 나눠줘"
- 로그인된 브라우저 그대로 사용: 메일, 캘린더, 쇼핑몰처럼 로그인이 필요한 사이트도 이미 로그인된 브라우저를 열어 읽습니다.
- 소리로 듣고 말하기: 답변을 읽어 주고, 마이크나 PC 소리를 받아써서 활용합니다. (받아쓰기는 로컬 Whisper 필요)

## 주요 기능

| | |
|---|---|
| PIP 창 | 테두리 없는 항상 위 창. 단축키로 보이기/숨기기, 트레이로 숨기기, 다크/라이트 테마, 불투명도 조절 |
| 대화 관리 | 세션 이어가기, 최근 대화 목록, 이전 메시지·도구 실행·생각 다시 보기, 모델 선택 |
| 화면 제어 | 내장 MCP 서버로 스크린샷, 클릭, 입력, 단축키, 스크롤, 창 전환, 프로그램 열기, 말하기, 듣기 |
| 보안 훅 | 모든 도구 호출을 규칙으로 검사. 위험한 작업은 즉시 차단하고, 주의할 작업은 승인 창을 띄움. 오류가 나면 무조건 차단 |
| 긴급 정지 | 어디서든 `Ctrl+Alt+Q`로 Claude와 그 하위 작업을 즉시 종료 |

## 동작 방식

```
 [pipclaw 창] ──지시──▶ claude -p (Claude Code CLI)
      ▲                    │
      │ 진행 상황           ├─ 도구 호출마다 ──▶ pipclaw --hook (보안 검사, 필요하면 승인 요청)
      │                    └─ 화면 조작 ──────▶ pipclaw --mcp  (스크린샷·마우스·키보드)
      └──────── 승인 요청 / 결과 ◀──────────────────┘
```

하나의 실행 파일이 세 가지 역할을 합니다. 창을 띄우는 앱, Claude Code의 `PreToolUse` 보안 훅, 화면 제어용 MCP 서버입니다. 훅과 MCP 설정은 pipclaw가 실행할 때마다 직접 넘기므로, 사용자의 Claude Code 설정 파일은 건드리지 않습니다.

## 시작하기

**필요한 것**

- Windows 10/11 (Linux는 구조만 준비되어 있음)
- [Rust](https://rustup.rs) 1.88 이상
- Claude Code: [Claude Desktop](https://claude.ai/download)을 설치했다면 그 안의 Claude Code를 자동으로 찾아 씁니다. 따로 설치하려면 PowerShell에서 `irm https://claude.ai/install.ps1 | iex`

**빌드와 실행**

```powershell
git clone https://github.com/minirang/pipclaw.git
cd pipclaw
cargo run --release
```

창이 뜨면 입력 바에 할 일을 적고 Enter를 누르세요. `Alt+Space`로 창을 숨기거나 다시 열 수 있습니다.

## 설정

입력 바의 톱니바퀴 아이콘에서 대부분의 설정을 바로 바꿀 수 있습니다.

설정 파일 위치:
- `%APPDATA%\pipclaw\config.toml` (기본)
- `pipclaw.exe`와 같은 폴더에 `config.toml`이 있으면 그 파일을 우선 사용 (휴대용 모드)

모든 항목과 기본 보안 규칙은 [`config.example.toml`](config.example.toml)에 설명되어 있습니다.

### 음성 받아쓰기 (선택)

마이크 버튼과 `listen` 도구는 로컬 음성 인식 프로그램 [whisper.cpp](https://github.com/ggml-org/whisper.cpp)를 사용합니다.

1. whisper.cpp Releases에서 Windows용 zip을 받아 풀고, 모델 파일(`ggml-large-v3-turbo.bin` 등)을 받습니다.
2. 설정의 **음성 명령**에 `"C:/tools/whisper/whisper-cli.exe" -m {model} -f {wav} -nt -l ko`, **음성 모델**에 모델 파일 경로를 넣습니다.

## 보안

pipclaw는 Claude가 실수로 위험한 일을 하지 않도록 막는 데 초점을 둡니다.

- **즉시 차단**: 디스크 포맷, 루트 삭제, 시스템 폴더 삭제, 다운로드한 스크립트 바로 실행 등
- **승인 후 실행**: 파일 삭제, 강제 푸시, 패키지 설치, 프로세스 종료, 민감 파일 접근, 실행 창(Win+R) 열기 등
- 승인 창의 [허용]은 사람이 직접 누른 클릭만 인정합니다. 프로그램이 보낸 가짜 입력이나 UI 자동화로는 눌리지 않습니다.
- 훅에 문제가 생기거나 시간이 초과되면 항상 차단 쪽으로 처리합니다.

규칙은 정규식으로 되어 있어 의도적인 우회까지 막지는 못합니다. 중요한 작업은 결과를 직접 확인하세요.

## 개발

```powershell
cargo test                      # 테스트
cargo build --features shot     # 화면 미리보기용 빌드 (src/shot.rs 참고)
```

| 모듈 | 역할 |
|---|---|
| `app`, `ui`, `timeline` | PIP 창, 테마와 위젯, 진행 기록 |
| `claude`, `history` | CLI 실행과 스트림 해석, 이전 대화 불러오기 |
| `hook`, `policy`, `approval`, `ipc` | 보안 훅, 규칙 판정, 승인 창, 훅과 창 사이 통신 |
| `mcp`, `screen`, `action` | 화면 제어 MCP 서버, 스크린샷, 키보드·마우스 입력 |
| `voice`, `stt` | 음성 출력, 녹음과 받아쓰기 |
| `config`, `tray`, `platform` | 설정, 트레이 아이콘, OS별 코드 |

## 라이선스

[Apache License 2.0](LICENSE)

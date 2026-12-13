//! HTTP API автоматизации: скрипты ввода, состояние игры, кольцевой буфер логов.
//!
//! Сервер слушает `127.0.0.1:5223` (собственный минимальный HTTP-сервер на
//! `TcpListener`) в отдельном потоке. Render-цикл продвигает активный скрипт
//! (подача ввода через `replay::set_input_override` и keybind-эмуляцию
//! ripper/blade), пишет кадры в кольцевой буфер и обновляет снимок `/state`.
//! HTTP-поток только читает `SharedState` (Arc<Mutex>).
//!
//! Собственный сервер вместо tiny_http: tiny_http не выставляет таймауты на
//! сокетах (клиент может заблокировать поток навсегда в `respond`/чтении тела)
//! и порождает неуправляемые внутренние потоки (accept + TaskPool + на каждое
//! соединение), которые остаются живыми на выгруженном коде DLL при eject.
//! Здесь один поток, неблокирующий accept с опросом stop-флага и таймауты
//! read/write на каждом соединении — `shutdown()` гарантированно завершает
//! поток за ограниченное время.
//!
//! Дизайн — `docs/API.md`.

use crate::game;
use crate::logger;
use crate::segment;
use crate::tas::addresses;
use crate::tas::hooks;
use crate::tas::replay;
use crate::tas::types::{InputOverride, InputUnit, PlayerState};
use crate::ui::UiState;
use drmod_replay_types::script::{
    EnemyCondition, MAX_SCRIPT_FRAMES, RestartSpec, ScriptCommand, ScriptInput, ScriptRequest,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Адрес и порт HTTP API.
const BIND_ADDR: &str = "127.0.0.1:5223";
/// Ёмкость кольцевого буфера логов (60 FPS × 60 сек).
const RING_CAPACITY: usize = 3600;
/// Окно расчёта живого FPS — за сколько последних миллисекунд буфера считаем.
const FPS_WINDOW_MS: u64 = 500;
/// Лимит тела запроса (защита от гигантских скриптов). Для сжатого тела
/// (`Content-Encoding: gzip`) это лимит **сжатых** байт на проводе.
const MAX_BODY_BYTES: u64 = 64 * 1024;
/// Лимит **распакованного** тела: сжатое тело позволяет упаковать много в
/// 64 КиБ, поэтому распаковка ограничена отдельно (защита от «zip-бомбы»,
/// которая съела бы память 32-битного процесса игры).
const MAX_INFLATED_BYTES: u64 = 8 * 1024 * 1024;
/// Максимум кадров в ответе /logs.
const MAX_LOG_LIMIT: usize = 5000;
/// Таймаут чтения/записи на клиентском сокете: клиент, который не читает
/// ответ или не досылает тело, не может заблокировать HTTP-поток навсегда
/// (иначе join в shutdown() зависнет на выгрузке DLL).
const IO_TIMEOUT: Duration = Duration::from_secs(1);
/// Пауза accept-цикла при отсутствии соединений (неблокирующий listener) —
/// shutdown() будит поток максимум за это время.
const ACCEPT_POLL_MS: u64 = 10;
/// Лимит заголовков запроса (защита от гигантских заголовков).
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Встроенный скрипт NumPad4: бег ~1 сек → прыжок на бегу → лёгкий удар →
/// поворот камеры. Ровно текущее поведение `update_input_injection`.
/// В release используется только через HTTP (POST /script/run) — отсюда allow.
#[allow(dead_code)]
const BUILTIN_SCRIPT: &str = r#"{
  "name": "run-jump-attack",
  "commands": [
    { "t": 0,  "duration": 60, "input": { "forward": true } },
    { "t": 45, "duration": 2,  "input": { "jump": true } },
    { "t": 85, "duration": 2,  "input": { "light_attack": true } },
    { "t": 95, "duration": 35, "input": { "camera": [300, 0] } }
  ]
}"#;

/// Статус скрипта.
#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum ScriptStatus {
    /// Идёт фаза рестарта миссии (поле `restart`) — меню паузы, стрелки, confirm.
    Restarting,
    /// Взведён с триггером старта по позиции — ждёт попадания игрока в зону.
    Armed,
    Running,
    Done,
    Stopped,
}

impl ScriptStatus {
    /// Активен ли скрипт: держит слот, второй `POST /script/run` получает 409.
    fn is_active(self) -> bool {
        matches!(self, Self::Restarting | Self::Armed | Self::Running)
    }
}

/// Имя фазы скрипта для `/logs` (совпадает с JSON-статусом в `/script/{id}`).
fn script_phase_name(status: ScriptStatus) -> &'static str {
    match status {
        ScriptStatus::Restarting => "restarting",
        ScriptStatus::Armed => "armed",
        ScriptStatus::Running => "running",
        ScriptStatus::Done => "done",
        ScriptStatus::Stopped => "stopped",
    }
}

/// DTO скрипта (`commands`/`input`/`trigger`/`restart`) живут в
/// `drmod_replay_types::script` — общие с инструментами, чтобы сгенерированный
/// `drmod-script-gen` JSON гарантированно принимался модом (docs/API.md §4).
/// Семантика входов и признак пустоты — там же.

/// Условие по врагу (`EnemyCondition`) описано в `drmod_replay_types::script`;
/// здесь — только его проверка на текущем кадре.

/// Выполнено ли условие по врагу.
fn enemy_condition_ok(
    cond: &EnemyCondition,
    enemy: &crate::tas::types::EnemyState,
    player_pos: [f32; 3],
    player_vel_y: f32,
) -> bool {
    if enemy.found == 0 || (!cond.anim.is_empty() && !cond.anim.contains(&enemy.r_anim)) {
        return false;
    }
    if enemy.frame < cond.frame_min || enemy.frame > cond.frame_max {
        return false;
    }
    let dy = enemy.pos[1] - player_pos[1];
    if enemy.blade_y - player_pos[1] < cond.blade_dy_min {
        return false;
    }
    if player_pos[1] < cond.player_y_min || player_pos[1] > cond.player_y_max {
        return false;
    }
    if player_vel_y > cond.player_vy_max {
        return false;
    }
    if cond.dist_max < f32::MAX {
        let dx = enemy.pos[0] - player_pos[0];
        let dz = enemy.pos[2] - player_pos[2];
        if (dx * dx + dy * dy + dz * dz).sqrt() > cond.dist_max {
            return false;
        }
    }
    true
}

/// Сколько кадров после конца рестарт-последовательности ждать loading, прежде
/// чем признать рестарт неудавшимся (~4 с: загрузка миссии начинается в пределах
/// секунды после `confirm`).
const RESTART_LOADING_WAIT: u32 = 240;

/// Команды фазы рестарта: pause → стрелки → confirm ×N.
///
/// Схема (проверено live 2026-09-10 на P118_BEACH): `pause` (START) открывает
/// меню; курсор ходит клавишами DirectInput (`dik`, мод подмешивает их после
/// опроса устройства — работает только при окне игры в фокусе); пункт Restart
/// открывает диалог «Restart from last checkpoint?» с уже выбранным YES,
/// поэтому нужно два `confirm`. Тип `RestartSpec` с дефолтами общий
/// (`drmod_replay_types::script`), а DIK-коды клавиш меню принадлежат моду —
/// поэтому сборка команд живёт здесь, а не в общем крейте.
fn restart_commands(spec: RestartSpec) -> Vec<ScriptCommand> {
    let menu = |dik: u32, t: u32| ScriptCommand {
        t,
        duration: spec.hold,
        input: ScriptInput {
            dik_key: Some(dik),
            ..Default::default()
        },
        when_enemy: None,
    };
    let confirm = |t: u32| ScriptCommand {
        t,
        duration: 3,
        input: ScriptInput {
            confirm: true,
            ..Default::default()
        },
        when_enemy: None,
    };
    let pause = ScriptCommand {
        t: 0,
        duration: 3,
        input: ScriptInput {
            pause: true,
            ..Default::default()
        },
        when_enemy: None,
    };
    let mut cmds = vec![pause];
    let mut t = 3 + spec.open_gap;
    for _ in 0..spec.ups {
        cmds.push(menu(addresses::DIK_UP, t));
        t += spec.hold + spec.gap;
    }
    for _ in 0..spec.downs {
        cmds.push(menu(addresses::DIK_DOWN, t));
        t += spec.hold + spec.gap;
    }
    for i in 0..spec.confirms {
        cmds.push(confirm(t));
        let last = i + 1 == spec.confirms;
        t += 3 + if last { spec.tail } else { spec.confirm_gap };
    }
    cmds
}

/// Фаза, в которую переходит скрипт после рестарта: команды пользователя и
/// статус (Armed — ждать триггер, либо Running — если триггера нет).
struct PendingScript {
    commands: Vec<ScriptCommand>,
    total_frames: u32,
    status: ScriptStatus,
}

/// Активный (или последний) скрипт.
struct ScriptState {
    id: u32,
    name: String,
    /// Скрипт как `.tas`, если он выразим текстом (иначе `None`): `GET /script/{id}.tas`
    /// отдаёт ровно то, что было запущено. Заполняется и для `.tas`-тела, и для JSON,
    /// который в текст конвертируется.
    text: Option<String>,
    commands: Vec<ScriptCommand>,
    frame: u32,
    status: ScriptStatus,
    total_frames: u32,
    /// Точка триггера старта (если скрипт взведён через `trigger.pos`).
    trigger: Option<segment::Vec3>,
    /// Старт через столько тиков симуляции после взвода (`trigger.ticks`).
    trigger_ticks: Option<u64>,
    /// Накоплено тиков симуляции в фазе `Armed` (для `trigger_ticks`).
    armed_ticks: u64,
    /// Следующая фаза (заполняется, когда скрипт стартует с рестарта).
    pending: Option<PendingScript>,
    /// Игрок был найден за время скрипта: отличает реальный loading (надо
    /// остановить) от меню, в котором скрипт и стартовал (меню-скрипты).
    player_was_found: bool,
    /// Кадры срабатывания условных команд (`when_enemy`) — по индексу команды:
    /// условная команда срабатывает один раз.
    fired_at: Vec<Option<u32>>,
}

impl ScriptState {
    /// Список «условные команды ещё не сработали».
    fn new_fired(commands: &[ScriptCommand]) -> Vec<Option<u32>> {
        vec![None; commands.len()]
    }
}

/// Один кадр кольцевого буфера (сырые данные, JSON-форма — `LogFrameJson`).
#[derive(Clone)]
struct LogFrame {
    t_ms: u64,
    frame: u32,
    script_id: Option<u32>,
    /// Статус меню на кадре — без него нельзя проверить сценарии меню
    /// (пауза/рестарт): переходы InGame→PauseMenu→NONE видны только здесь.
    menu_status: &'static str,
    /// Сырой `GameMenuStatus` (число): по нему разводятся общие D-pad-биты
    /// (0x1 weapon_select/menu_left, 0x8 ar_mode/menu_up, 0x10 jump/confirm)
    /// при выгрузке кольца в скрипт (`drmod-script::record`). `menu_status`
    /// остаётся человекочитаемой строкой для логов.
    menu_status_raw: i32,
    /// Фаза скрипта на кадре (`restarting`/`armed`/`running`/`done`): кадры
    /// до загрузки принадлежат фазе рестарта, и метрики полёта надо считать
    /// только по `running`.
    script_phase: Option<&'static str>,
    /// Ближайший враг: подброс даёт его атака (анимация 19 «прыжок на игрока»),
    /// поэтому sweep'у нужно видеть окно анимации врага в кадре.
    enemy: crate::tas::types::EnemyState,
    /// Что мы подали через override на этом кадре. В паузе `input` (cur_in)
    /// залипает на бите паузы и поданных битов не показывает — навигацию
    /// в меню видно только здесь.
    fed_down_bits: u32,
    fed_pressed_bits: u32,
    fed_left_stick: [f32; 2],
    /// Keybind-ввод кадра (`ripper`/`lock_on`/`item`/`codec`/`camera_reset`/`zandatsu`/`dodge` …):
    /// битмаски `down`/`pressed`, бит — индекс `KEYBIND_*`. Эти действия не проходят через
    /// `InputUnit`, поэтому без них выгрузка ввода их не видит (`drmod-script::record`).
    keybind_down_bits: u32,
    keybind_pressed_bits: u32,
    pos: [f32; 3],
    rot: [f32; 3],
    vel: [f32; 3],
    hp: i32,
    r_anim: i32,
    ripper: i32,
    /// Ripper edge on this frame by either activation path: keybind 11 (the R key) or the console
    /// L3+R3 combo, which the game reads straight out of `InputUnit`
    /// (`drmod_replay_types::input_bits::ripper_stick_combo`, RVA 0x8106AD). Without it a pad
    /// toggle is invisible in the logs: it leaves no bit in `keybind_*_bits`, and `ripper` is
    /// already the state (`m_bRipperModeEnabled`) — the consequence, not the input.
    ripper_pressed: bool,
    blade: i32,
    camera_pos: [f32; 3],
    camera_look_at: [f32; 3],
    camera_roll: f32,
    input: InputUnit,
}

/// JSON-форма кадра лога: кнопки декодированы в имена (LLM-дружелюбно).
#[derive(Serialize)]
struct LogFrameJson {
    t_ms: u64,
    frame: u32,
    script_id: Option<u32>,
    menu_status: &'static str,
    menu_status_raw: i32,
    script_phase: Option<&'static str>,
    enemy: crate::tas::types::EnemyState,
    fed_down_bits: u32,
    fed_pressed_bits: u32,
    fed_left_stick: [f32; 2],
    keybind_down_bits: u32,
    keybind_pressed_bits: u32,
    pos: [f32; 3],
    rot: [f32; 3],
    vel: [f32; 3],
    hp: i32,
    r_anim: i32,
    ripper: i32,
    ripper_pressed: bool,
    blade: i32,
    camera_pos: [f32; 3],
    camera_look_at: [f32; 3],
    camera_rot: [f32; 3],
    input: InputJson,
}

/// Декодированный ввод кадра лога.
#[derive(Serialize)]
struct InputJson {
    buttons: Vec<&'static str>,
    /// Сырые битмаски InputUnit: нужны для меню-битов, которые пересекаются
    /// с игровыми (`confirm`==`jump` 0x10, `menu_up`==`ar_mode` 0x8,
    /// `menu_left`==`weapon_select` 0x1) — по именам их не различить.
    down_bits: u32,
    pressed_bits: u32,
    left_stick: [f32; 2],
    right_stick: [f32; 2],
}

/// Последний снимок состояния (обновляется в render, читается /state).
#[derive(Clone, Default)]
struct StateSnapshot {
    t_ms: u64,
    mission_id: i32,
    mission_name: String,
    menu_status: String,
    player_found: bool,
    pos: [f32; 3],
    rot: [f32; 3],
    vel: [f32; 3],
    hp: i32,
    r_anim: i32,
    ripper: i32,
    blade: i32,
    /// Позиция камеры (cCameraGame + 0x1B0) — позволяет проверять эффект
    /// camera/right_stick по логам (орбита при yaw, y при pitch), без
    /// визуального контроля.
    camera_pos: [f32; 3],
    /// Точка, куда камера смотрит (+0x1C0) — вместе с позицией даёт yaw/pitch.
    camera_look_at: [f32; 3],
    /// Крен камеры (+0x1F0).
    camera_roll: f32,
    /// Живая длительность кадра из `cSlowRateManager::m_fTickDifference` (мс,
    /// номинал 16.667) — видно, переживает ли нашу запись движок.
    dt_frame_ms: f32,
    /// Коэффициент кадра (`m_fTickRate`, номинал 1.0).
    dt_rate: f32,
}

/// `GET /health` — живость, версия, base_addr, uptime.
#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    base_addr: String,
    uptime_ms: u64,
}

/// `GET /state` — снимок игрока.
#[derive(Serialize)]
struct PlayerSnapshot {
    found: bool,
    pos: [f32; 3],
    rot: [f32; 3],
    vel: [f32; 3],
    hp: i32,
    r_anim: i32,
    ripper: i32,
    blade: i32,
}

/// Статус скрипта (в `/state` и `/script/{id}`).
#[derive(Serialize)]
struct ScriptStatusJson {
    id: u32,
    name: String,
    status: ScriptStatus,
    frame: u32,
    total_frames: u32,
}

/// `GET /state` — снимок камеры: позиция, look-at точка, углы
/// (yaw/pitch/roll, выводятся из pos→lookAt и m_fRoll).
#[derive(Serialize)]
struct CameraSnapshot {
    pos: [f32; 3],
    look_at: [f32; 3],
    rot: [f32; 3],
}

/// `GET /state` — кап кадров (`POST /fps`): режим и действующий лимит.
#[derive(Serialize)]
struct FpsCapSnapshot {
    /// `game` — кап игры, `off` — снят, `<N> fps` — свой лимит.
    cap: String,
    /// Действующий лимит кадров/с (`null` — кап снят). В режиме «как в игре» он
    /// посчитан из живого периода пацера (50 → 60, 100 → 30) — ровно поэтому в
    /// снимке лимит, а не само поле периода: в режимах мода поле перезаписывается
    /// каждый кадр, и чтение «сырого» значения давало гонку с сеттером движка.
    limit: Option<u32>,
}

/// `GET /state` — headless-режим (`POST /render`): что именно снято с отрисовки.
/// Та же форма — у ответа `POST /render`.
#[derive(Serialize)]
struct RenderSnapshot {
    /// Overlay мода (окна imgui и 3D-маркеры) не строится и не рисуется.
    skip_overlay: bool,
    /// Настоящий `Present` не вызывается — кадр не выводится на экран.
    skip_present: bool,
    /// Вызовы отрисовки геометрии игры возвращают `D3D_OK`: игра проходит весь
    /// свой кадровый код, но GPU ничего не растеризует.
    skip_draw: bool,
    /// Заглушки отрисовки уже стоят (ставятся лениво, из render-цикла).
    draw_hooked: bool,
    /// Идёт headless-прогон (`{"headless": true}`): скипы + снятый кап кадров,
    /// возврат по концу прогона скрипта.
    headless: bool,
    /// Прогон в режиме `hold`: авто-возврата нет, вернуть должен клиент.
    hold: bool,
}

/// `GET /state` — текущий снимок игры + статус скрипта + fps.
#[derive(Serialize)]
struct StateResponse {
    t_ms: u64,
    mission_id: i32,
    mission_name: String,
    menu_status: String,
    player: PlayerSnapshot,
    camera: CameraSnapshot,
    script: Option<ScriptStatusJson>,
    fps: f32,
    /// Счётчик тиков симуляции (детур `updateInputUnit`): по нему видно, сколько
    /// шагов игра делает за секунду при разной дельте кадра — подброс от
    /// риппера считается по числу тиков за «медленную секунду».
    sim_ticks: u64,
    /// Шаг времени движка (см. `POST /dt`).
    dt: DtSnapshot,
    /// Режим пина RNG решений ИИ (см. `POST /rng`): `off`/`lo`/`mid`/`hi`/`seed`.
    rng_pin: String,
    /// Последний записанный сид LCG (режим `seed`).
    rng_seed: u32,
    /// Скип катсцены «как на консоли» (`game::cutscene_skip`):
    /// `off`/`armed`/`closing`/`skipped`.
    cutscene_skip: String,
    /// Скип стартовой лого-секвенции (`game::intro_skip`): `on`/`off`.
    intro_skip: String,
    /// Кап кадров (`POST /fps`).
    fps_cap: FpsCapSnapshot,
    /// Headless-режим (`POST /render`).
    render: RenderSnapshot,
}

/// Шаг времени движка: живая дельта кадра и признак фиксированного тика.
#[derive(Serialize)]
struct DtSnapshot {
    /// Включён ли фиксированный тик (`POST /dt`).
    fixed: bool,
    /// Значение, которым подменяем дельту, мс (по умолчанию номинал 16.667).
    fixed_ms: f32,
    /// Измеренная движком длительность кадра, мс (номинал 16.667).
    frame_ms: f32,
    /// Коэффициент кадра = `frame_ms / 16.667` (номинал 1.0).
    rate: f32,
    /// Кадров движка с момента включения фиксированного шага (счётчик
    /// синтетических часов `m_fTicks`).
    frames: u64,
    /// Последнее поданное значение `m_fTicks` (мс) — растёт ровно на `fixed_ms`
    /// за кадр; по нему видно, идут ли часы анимации линейно.
    synth_ticks_ms: f32,
    /// База синтетических часов (мс).
    synth_base_ms: f32,
    /// Ведутся ли синтетические часы `m_fTicks` (A/B: выключение оставляет
    /// фиксированную дельту, но анимация идёт по реальному времени).
    ticks: bool,
}

/// `POST /dt` — ответ.
#[derive(Serialize)]
struct DtResponse {
    fixed: bool,
    /// Чем подменяем дельту, мс.
    ms: f32,
    /// Ведутся ли синтетические часы `m_fTicks`.
    ticks: bool,
    /// Абсолютный адрес `cSlowRateManager` (для сверки с зондом).
    addr: String,
}

/// `POST /fps` — ответ: режим капа и записанный период пацера (единицы 3·мс).
#[derive(Serialize)]
struct FpsResponse {
    cap: String,
    /// Действующий лимит кадров/с (`null` — кап снят), как в `/state`.
    limit: Option<u32>,
    /// Что именно записано в поле пацера: 0 — кап снят, N — период = 3000/N
    /// (в режиме «как в игре» — значение, которое держит движок для 60 FPS).
    period: u32,
    /// Абсолютный адрес цели пацера (для сверки с зондом).
    addr: String,
}

/// `POST /rng` — ответ: режим пина RNG.
#[derive(Serialize)]
struct RngResponse {
    /// `off` | `lo` | `mid` | `hi`.
    pin: String,
}

/// `GET/POST /watch` — ответ аппаратной точки останова (debug-only).
#[cfg(debug_assertions)]
#[derive(Serialize)]
struct WatchResponse {
    /// Точка стоит хотя бы на одном потоке.
    armed: bool,
    /// Адрес, на который поставлена точка (запись 4 байт).
    addr: String,
    /// Сколько потоков получили точку.
    threads: usize,
    /// Всего срабатываний с момента взвода.
    total: u64,
    /// Уникальные пары «Eip писателя ← адрес возврата вызывающего»: по
    /// вызывающему видно, откуда пришло решение (у сеттера без пролога на
    /// момент записи `[esp]` — адрес возврата).
    hits: Vec<String>,
}

/// `POST /script/run` — ответ.
#[derive(Serialize)]
struct ScriptRunResponse {
    script_id: u32,
    name: String,
    total_frames: u32,
    /// `armed` — скрипт взведён и ждёт триггера, `running` — выполняется.
    status: ScriptStatus,
}

/// `POST /script/stop` — ответ.
#[derive(Serialize)]
struct ScriptStopResponse {
    stopped: bool,
    script_id: u32,
}

/// `POST /eject` — ответ. Сам eject выполняет render-цикл (см. `handle_eject`).
#[derive(Serialize)]
struct EjectResponse {
    ejecting: bool,
}

/// `POST /phase` — ответ. Саму смену фазы выполняет render-цикл
/// (см. `handle_phase`): движок не потокобезопасен.
#[derive(Serialize)]
struct PhaseResponse {
    id: String,
    arg2: i32,
    arg3: i32,
    mode: u32,
    queued: bool,
}

/// `POST /order` — ответ: заказ смены подфазы штатной функцией движка.
#[derive(Serialize)]
struct OrderResponse {
    name: String,
    arg: u32,
    clear_event: bool,
    queued: bool,
}

/// `GET /logs` — ответ.
#[derive(Serialize)]
struct LogsResponse {
    from_ms: u64,
    to_ms: u64,
    count: usize,
    frames: Vec<LogFrameJson>,
}

/// Ошибка: `{ "error": "..." }`.
#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

/// Тело ответа — один из типизированных JSON-ответов (untagged: сериализуется
/// как содержимое варианта).
#[derive(Serialize)]
#[serde(untagged)]
enum Response {
    Health(HealthResponse),
    /// `Box` — снимок заметно больше остальных ответов; на JSON не влияет.
    State(Box<StateResponse>),
    ScriptRun(ScriptRunResponse),
    ScriptStop(ScriptStopResponse),
    ScriptStatus(ScriptStatusJson),
    Logs(LogsResponse),
    Eject(EjectResponse),
    Phase(PhaseResponse),
    Order(OrderResponse),
    Dt(DtResponse),
    Fps(FpsResponse),
    Rng(RngResponse),
    /// Ответ `POST /render` — та же форма, что `render` в `/state`.
    Render(RenderSnapshot),
    #[cfg(debug_assertions)]
    Watch(WatchResponse),
    /// `GET /script/{id}.tas` — скрипт как `.tas`-текст, а не JSON.
    Text(String),
    Error(ErrorResponse),
}

/// Кольцевой буфер кадров: при переполнении старые кадры вытесняются.
struct RingBuffer {
    frames: VecDeque<LogFrame>,
    capacity: usize,
}

impl RingBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn push(&mut self, frame: LogFrame) {
        if self.frames.len() == self.capacity {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }

    fn query(
        &self,
        from_ms: u64,
        to_ms: u64,
        script_id: Option<u32>,
        limit: usize,
    ) -> Vec<LogFrame> {
        self.frames
            .iter()
            .filter(|f| f.t_ms >= from_ms && f.t_ms <= to_ms)
            .filter(|f| script_id.is_none_or(|id| f.script_id == Some(id)))
            .take(limit)
            .cloned()
            .collect()
    }
}

/// `cSlowRateManager` (движковый менеджер шага времени) — singleton по
/// `base + 0x17E93B0` (ref/mgr-plugin-sdk, смещения сверены с дизассемблером
/// `startup`/`setTickDelay`). Здесь игра держит измеренную длительность кадра:
/// `m_fTickDifference` (+0x8C) в миллисекундах — живой разброс 16.25–19.25 при
/// номинале 16.667 (то есть 52–61 FPS) — и коэффициент `m_fTickRate` (+0x7C),
/// равный `diff / 16.667`, который читают анимация и кинематика. Разброс этой
/// дельты и есть дрейф, из-за которого одинаковые прогоны расходились.
const SLOW_RATE_MANAGER: usize = 0x17E93B0;
const SRM_TICK_RATE: usize = 0x7C;
const SRM_TICKS: usize = 0x80;
const SRM_TICK_DIFF: usize = 0x8C;
const SRM_UNIT0_DELTA: usize = 0x48;
/// Состояние глобального LCG решений ИИ (`randRange`/`randFloat`).
const RNG_STATE: usize = 0x19D0814;
/// Цель пацера кадров: период кадра в единицах 3·мс. Каждый кадр главного
/// цикла (`0xB98AD0(mode)`) движок кладёт сюда `3000·period_с`: 50 = 16.67 мс
/// (60 FPS, геймплей), 100 = 33.3 мс (30 FPS, меню/ролики). Пацер `0xB98070`
/// зовётся из главного цикла сразу после `Present` (`0xB9D650` → `0xB98070`) и
/// спит (`Sleep(остаток/3)`) с перепроверкой, пока с прошлого кадра не пройдёт
/// этот период. `0` — условие `target <= elapsed` выполняется сразу, пацер не
/// ждёт (кадры без капа). См. `POST /fps`.
const FRAME_PACER_PERIOD: usize = 0x1B206EC;
/// Номинал движка: 1/60 с в миллисекундах и коэффициент 1.0.
const NOMINAL_FRAME_MS: f32 = 16.666_668;
const NOMINAL_RATE: f32 = 1.0;

/// «Кормить движку фиксированный тик» (`POST /dt`, по умолчанию выключено):
/// в детуре `updateInputUnit` перезаписываем измеренную дельту кадра номиналом.
static FIXED_DT: AtomicBool = AtomicBool::new(false);
/// Значение фиксированной дельты, мс (f32 в битах — `AtomicF32` в std нет).
/// Номинал движка 16.667, но при 57 FPS реальная средняя ~17.5: физика шла по
/// ней, и фиксация другого значения возвращает прежние дуги уже без разброса.
static FIXED_DT_MS_BITS: AtomicU32 = AtomicU32::new(f32::to_bits(NOMINAL_FRAME_MS));
/// Абсолютный адрес `cSlowRateManager` (base + 0x17E93B0); 0 — не включено.
static SRM_ADDR: AtomicUsize = AtomicUsize::new(0);
/// Вести ли синтетические часы `m_fTicks` (по умолчанию — да). Выключатель для
/// A/B: с ним анимация идёт по линейным 1/60-часам, без него — по реальному
/// времени движка (при фиксированной дельте физика стабильна, а анимация нет).
static SYNTH_TICKS: AtomicBool = AtomicBool::new(true);

/// Режим капа кадров (`POST /fps`): `0` — как в игре, `1` — снят совсем,
/// `2` — свой лимит в `FPS_CAP_VALUE` кадров/с.
static FPS_CAP_MODE: AtomicU32 = AtomicU32::new(0);
/// Кадров в секунду для режима своего лимита (1..1000).
static FPS_CAP_VALUE: AtomicU32 = AtomicU32::new(60);

/// Авто-режим headless-прогона (`POST /render {"headless": true}`): мод держит
/// снятую отрисовку и снятый кап кадров, а по концу прогона скрипта возвращает
/// всё сам — рендер и кап «как в игре». Отдельный путь от гранулярных `skip_*`
/// (те для замеров по одному выключателю и кап не трогают).
static HEADLESS_AUTO: AtomicBool = AtomicBool::new(false);
/// `hold`: не возвращать автоматически — клиент вернёт сам (`{"reset": true}`).
/// Нужен сериям прогонов (демо с `--runs N`), где конец одного прогона — не
/// конец сессии.
static HEADLESS_HOLD: AtomicBool = AtomicBool::new(false);
/// В этом headless-прогоне скрипт уже доходил до `Running`: концом прогона
/// считаем только финал реально стартовавшего скрипта (остановка на loading до
/// старта прогоном не считается).
static HEADLESS_SAW_RUN: AtomicBool = AtomicBool::new(false);
/// Кап, который был до headless-прогона: `(режим, значение)` — возвращаем ровно
/// его, чтобы не перетирать ручные настройки (`/fps`).
static HEADLESS_PREV_CAP_MODE: AtomicU32 = AtomicU32::new(0);
static HEADLESS_PREV_CAP_VALUE: AtomicU32 = AtomicU32::new(60);

/// Период пацера (единицы 3·мс) для текущего режима капа; `None` — режим «как
/// в игре», поле движка не трогаем.
fn fps_cap_period() -> Option<u32> {
    match FPS_CAP_MODE.load(Ordering::Relaxed) {
        1 => Some(0),
        2 => Some(3000 / FPS_CAP_VALUE.load(Ordering::Relaxed).clamp(1, 1000)),
        _ => None,
    }
}

/// Имя режима капа для `/state` и ответов.
fn fps_cap_name() -> String {
    match FPS_CAP_MODE.load(Ordering::Relaxed) {
        1 => "off".to_string(),
        2 => format!("{} fps", FPS_CAP_VALUE.load(Ordering::Relaxed)),
        _ => "game".to_string(),
    }
}

/// Пишет период пацера текущего режима (`POST /fps`). Зовётся каждый кадр из
/// render-цикла: render идёт внутри `Present`, то есть уже после того, как
/// движок выставил свой период, и до ожидания пацера, — запись всегда успевает.
/// Движок перезаписывает период при смене режима кадра (меню ↔ бой), поэтому
/// одноразовой записи мало. В режиме «как в игре» не делает ничего (ни одного
/// лишнего чтения памяти в горячем пути).
pub(crate) fn apply_fps_cap(base_addr: usize) {
    let Some(period) = fps_cap_period() else {
        return;
    };
    if base_addr == 0 {
        return;
    }
    // SAFETY: base_addr != 0 (проверено выше) — база модуля игры; FRAME_PACER_PERIOD — RVA в его
    // статике.
    unsafe {
        *((base_addr + FRAME_PACER_PERIOD) as *mut u32) = period;
    }
}

/// Живой период пацера из памяти движка (единицы 3·мс); 0 — не прочитан.
fn pacer_period(base_addr: usize) -> u32 {
    if base_addr == 0 {
        return 0;
    }
    // SAFETY: base_addr != 0 (проверено выше); FRAME_PACER_PERIOD — период пацера в статике модуля.
    unsafe { *((base_addr + FRAME_PACER_PERIOD) as *const u32) }
}

/// Действующий лимит кадров/с: в своих режимах — из режима (точно, без чтения
/// памяти), в режиме «как в игре» — из живого периода пацера (`50` → 60 FPS,
/// `100` → 30 FPS); `None` — кап снят (или период не прочитан).
fn fps_cap_limit(base_addr: usize) -> Option<u32> {
    match FPS_CAP_MODE.load(Ordering::Relaxed) {
        1 => None,
        2 => Some(FPS_CAP_VALUE.load(Ordering::Relaxed).clamp(1, 1000)),
        _ => match pacer_period(base_addr) {
            0 => None,
            period => Some(3000 / period),
        },
    }
}

/// Снимок капа кадров для меню Settings: `(режим, значение)`. Режим: 0 — как
/// в игре, 1 — снят, 2 — свой лимит в значении кадров/с.
pub(crate) fn fps_cap_state() -> (u32, u32) {
    (
        FPS_CAP_MODE.load(Ordering::Relaxed),
        FPS_CAP_VALUE.load(Ordering::Relaxed),
    )
}

/// Ставит режим капа кадров (`0` — как в игре, `1` — снят, `2` — свой лимит) и
/// сразу пишет период пацера. Общий путь `POST /fps` и меню Settings; значение
/// пишется лишь в режиме своего лимита. Возвращает записанный период (единицы
/// 3·мс).
pub(crate) fn set_fps_cap(base_addr: usize, mode: u32, value: u32) -> u32 {
    if mode == 2 {
        FPS_CAP_VALUE.store(value.clamp(1, 1000), Ordering::Relaxed);
    }
    FPS_CAP_MODE.store(mode, Ordering::Relaxed);
    // Пишем сразу (не ждём следующего кадра): в режиме «как в игре» возвращаем
    // значение, которое движок и так держит для 60 FPS.
    let period = fps_cap_period().unwrap_or(3000 / 60);
    if base_addr != 0 {
        // SAFETY: base_addr != 0 (проверено выше); пишем период пацера в статику модуля из
        // render-цикла.
        unsafe { *((base_addr + FRAME_PACER_PERIOD) as *mut u32) = period };
    }
    period
}

/// Включает/выключает headless-прогон (`POST /render {"headless": …}`).
///
/// Включение: снять отрисовку (overlay + заглушки отрисовки геометрии игры)
/// **и** снять кап кадров — без снятого капа прогон упирается в пацер игры, а
/// без заглушек остаётся CPU-часть отрисовки. Прежний кап запоминается и
/// возвращается при выходе (ручные `/fps` не перетираем).
///
/// `Present` в этом режиме **не** снимается: замеры 2026-09-15 показали, что
/// выигрыша он не даёт (17.4–17.9 с на прогон против 13.8–15.1 с у заглушек
/// отрисовки), а вместе с заглушками роняет игру (`0xC0000005` в `d3d9.dll`).
/// Остаётся отдельным экспериментальным флагом `skip_present`.
///
/// Выключение (или конец прогона, см. `headless_service`) возвращает рендер и
/// прежний кап — поэтому клиенту не нужно помнить про `reset`: если скрипт
/// доиграл, игра сама снова рисует.
pub(crate) fn set_headless(base_addr: usize, on: bool, hold: bool) {
    if on {
        if !HEADLESS_AUTO.swap(true, Ordering::Relaxed) {
            HEADLESS_PREV_CAP_MODE.store(FPS_CAP_MODE.load(Ordering::Relaxed), Ordering::Relaxed);
            HEADLESS_PREV_CAP_VALUE.store(FPS_CAP_VALUE.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        HEADLESS_HOLD.store(hold, Ordering::Relaxed);
        HEADLESS_SAW_RUN.store(false, Ordering::Relaxed);
        // overlay + заглушки геометрии; Present не трогаем (см. выше).
        crate::render_hooks::set_skip(Some(true), Some(false), Some(true));
        set_fps_cap(base_addr, 1, 0);
        logger::log_line(&format!(
            "api: headless-прогон вкл: без overlay, без геометрии игры и без капа{}",
            if hold {
                " (hold — возврат по reset от клиента)"
            } else {
                " (возврат по концу прогона)"
            }
        ));
    } else {
        finish_headless(base_addr, "запрос");
    }
}

/// Возврат из headless-прогона: рендер как был и прежний кап кадров.
/// `why` — для лога (`конец прогона` / `reset` / `запрос`).
pub(crate) fn finish_headless(base_addr: usize, why: &str) {
    let was_auto = HEADLESS_AUTO.swap(false, Ordering::Relaxed);
    HEADLESS_HOLD.store(false, Ordering::Relaxed);
    HEADLESS_SAW_RUN.store(false, Ordering::Relaxed);
    // Гранулярные скипы тоже гасим: headless-прогон выключает отрисовку целиком.
    crate::render_hooks::set_skip(Some(false), Some(false), Some(false));
    if was_auto {
        // Кап возвращаем только если его снял headless — иначе не трогаем ручные
        // настройки `/fps`.
        let mode = HEADLESS_PREV_CAP_MODE.load(Ordering::Relaxed);
        let value = HEADLESS_PREV_CAP_VALUE.load(Ordering::Relaxed);
        set_fps_cap(base_addr, mode, value);
        logger::log_line(&format!(
            "api: headless-прогон выкл ({}): рендер и кап вернулись ({})",
            why,
            fps_cap_name()
        ));
    } else {
        logger::log_line(&format!(
            "api: headless-прогон выкл ({}): рендер вернулся (авто-режима не было)",
            why
        ));
    }
}

/// Автоматика headless-прогона: пока скрипт реально шёл (`Running`), его финал
/// (`done`/`stopped`/скрипта нет) — это конец прогона, и мод сам возвращает
/// рендер и кап. Зовётся каждый кадр из `frame_update` (поток игры).
/// С `hold` автоматика выключена — серией прогонов управляет клиент.
fn headless_service(base_addr: usize, status: Option<ScriptStatus>) {
    if !HEADLESS_AUTO.load(Ordering::Relaxed) || HEADLESS_HOLD.load(Ordering::Relaxed) {
        return;
    }
    if status == Some(ScriptStatus::Running) {
        HEADLESS_SAW_RUN.store(true, Ordering::Relaxed);
        return;
    }
    let finished = HEADLESS_SAW_RUN.load(Ordering::Relaxed)
        && matches!(
            status,
            None | Some(ScriptStatus::Done | ScriptStatus::Stopped)
        );
    if finished {
        finish_headless(base_addr, "конец прогона");
    }
}

/// Снимок headless-прогона для `/state` и ответа `POST /render`: `(включён,
/// hold)`.
pub(crate) fn headless_state() -> (bool, bool) {
    (
        HEADLESS_AUTO.load(Ordering::Relaxed),
        HEADLESS_HOLD.load(Ordering::Relaxed),
    )
}

/// Пишет выбранную дельту кадра (см. `FIXED_DT`). Только записи по готовому
/// адресу: ни аллокаций, ни логов — это путь детура.
fn apply_fixed_dt() {
    let srm = SRM_ADDR.load(Ordering::Relaxed);
    if srm == 0 {
        return;
    }
    let ms = f32::from_bits(FIXED_DT_MS_BITS.load(Ordering::Relaxed));
    // Коэффициент держим согласованным с дельтой: движок считает его как
    // diff / номинал, и читать его может как анимация, так и кинематика.
    let rate = if NOMINAL_FRAME_MS > 0.0 {
        ms / NOMINAL_FRAME_MS
    } else {
        NOMINAL_RATE
    };
    let p = srm as *mut u8;
    // SAFETY: srm != 0 (проверено выше) — cSlowRateManager в статике модуля; поля — POD f32.
    unsafe {
        *(p.add(SRM_TICK_DIFF) as *mut f32) = ms;
        *(p.add(SRM_TICK_RATE) as *mut f32) = rate;
        *(p.add(SRM_UNIT0_DELTA) as *mut f32) = rate;
    }
}

/// Сколько раз обновитель времени кадра (`FRAME_TIME_UPDATE`) отработал с
/// момента включения фиксированного шага. Каждый его вызов — один кадр
/// движка; на этом счётчике строится синтетический `m_fTicks`.
static SYNTH_FRAMES: AtomicU64 = AtomicU64::new(0);
/// База синтетических часов (мс, f32 в битах): значение `m_fTicks` в момент
/// включения, чтобы часы продолжались без скачка.
static SYNTH_BASE_TICKS_BITS: AtomicU32 = AtomicU32::new(0);
/// Последнее отданное значение синтетического `m_fTicks` (мс) — для `/state`.
static SYNTH_LAST_TICKS_BITS: AtomicU32 = AtomicU32::new(0);

/// Детур `cSlowRateManager::updateFrameTime` (см. `hooks::frame_time_detour`):
/// вызывается после оригинала из главного цикла. При включённом фиксированном
/// шаге перезаписывает его поля — движок сам только что положил туда
/// `m_fTickDifference = t - m_fTicks` от реальных часов и `m_fTicks = t`;
/// мы заменяем всё на линейные 1/60-часы, поэтому и физика, и анимация, и
/// кинематика получают один и тот же шаг. Лишние кадры уходят в замедление
/// игры (часы `m_fTicks` идут медленнее реального времени), а не в разную
/// величину шага. При `flag == 0` движок делает сброс (обнуляет `m_fTicks`) —
/// не мешаем ему и лишь фиксируем дельту/коэффициент.
pub(crate) fn after_frame_time(srm: usize, flag: i32) {
    if !FIXED_DT.load(Ordering::Relaxed) || srm == 0 {
        return;
    }
    let ms = f32::from_bits(FIXED_DT_MS_BITS.load(Ordering::Relaxed));
    let rate = if NOMINAL_FRAME_MS > 0.0 {
        ms / NOMINAL_FRAME_MS
    } else {
        NOMINAL_RATE
    };
    let p = srm as *mut u8;
    let ticks = if flag == 0 {
        // Сброс: часы продолжат от нового нуля движка, у нас — от базы.
        SYNTH_FRAMES.store(0, Ordering::Relaxed);
        f32::from_bits(SYNTH_BASE_TICKS_BITS.load(Ordering::Relaxed))
    } else {
        let n = SYNTH_FRAMES.fetch_add(1, Ordering::Relaxed);
        let base = f32::from_bits(SYNTH_BASE_TICKS_BITS.load(Ordering::Relaxed));
        base + (n as f32 + 1.0) * ms
    };
    SYNTH_LAST_TICKS_BITS.store(ticks.to_bits(), Ordering::Relaxed);
    // SAFETY: srm != 0 (проверено выше) — this из детура updateFrameTime; поля — POD f32.
    unsafe {
        *(p.add(SRM_TICK_DIFF) as *mut f32) = ms;
        *(p.add(SRM_TICK_RATE) as *mut f32) = rate;
        *(p.add(SRM_UNIT0_DELTA) as *mut f32) = rate;
        // Часы анимации — только в режиме синтетических часов (A/B-выключатель).
        if SYNTH_TICKS.load(Ordering::Relaxed) {
            *(p.add(SRM_TICKS) as *mut f32) = ticks;
        }
    }
}

/// Продолжает синтетические часы от текущего `m_fTicks` движка (вызывается при
/// включении фиксированного шага). Без этого после включения `m_fTicks` скакнул
/// бы к старой базе.
fn capture_synth_base(srm: usize) {
    SYNTH_FRAMES.store(0, Ordering::Relaxed);
    if srm == 0 {
        SYNTH_BASE_TICKS_BITS.store(0, Ordering::Relaxed);
        return;
    }
    // SAFETY: srm != 0 (проверено выше) — cSlowRateManager; m_fTicks (+SRM_TICKS) — f32.
    let cur = unsafe { *((srm + SRM_TICKS) as *const f32) };
    SYNTH_BASE_TICKS_BITS.store(cur.to_bits(), Ordering::Relaxed);
    SYNTH_LAST_TICKS_BITS.store(cur.to_bits(), Ordering::Relaxed);
}

/// Снимок настроек фиксированного шага для меню Settings: `(включён, мс,
/// синтетические часы)`.
pub(crate) fn fixed_dt_state() -> (bool, f32, bool) {
    (
        FIXED_DT.load(Ordering::Relaxed),
        f32::from_bits(FIXED_DT_MS_BITS.load(Ordering::Relaxed)),
        SYNTH_TICKS.load(Ordering::Relaxed),
    )
}

/// Меняет только величину фиксированного шага (слайдер в меню Settings), не
/// перезахватывая базу синтетических часов.
pub(crate) fn set_fixed_dt_ms(ms: f32) {
    FIXED_DT_MS_BITS.store(ms.to_bits(), Ordering::Relaxed);
}

/// Включает/выключает фиксированный шаг и, если заданы, обновляет его дельту и
/// режим синтетических часов. Общий путь `POST /dt` и меню Settings: при
/// включении адрес `cSlowRateManager` считается от `base_addr`, а база
/// синтетических часов берётся от текущего `m_fTicks`.
pub(crate) fn set_fixed_dt(base_addr: usize, fixed: bool, ms: Option<f32>, ticks: Option<bool>) {
    if let Some(ms) = ms {
        FIXED_DT_MS_BITS.store(ms.to_bits(), Ordering::Relaxed);
    }
    if let Some(ticks) = ticks {
        SYNTH_TICKS.store(ticks, Ordering::Relaxed);
    }
    let addr = base_addr + SLOW_RATE_MANAGER;
    if fixed {
        SRM_ADDR.store(addr, Ordering::Relaxed);
        FIXED_DT.store(true, Ordering::Relaxed);
        if SYNTH_TICKS.load(Ordering::Relaxed) {
            capture_synth_base(addr);
        }
    } else {
        FIXED_DT.store(false, Ordering::Relaxed);
        SRM_ADDR.store(0, Ordering::Relaxed);
    }
}

/// Пин возвращаемого значения `randRange` (решения ИИ): 0 — выкл, 1 — `lo`,
/// 2 — середина диапазона, 3 — `hi`. Состояние LCG при этом всё равно крутится
/// оригиналом, поэтому прочие потребители RNG не страдают — подменяется только
/// значение, которое получает вызывающий.
static RNG_PIN: AtomicU32 = AtomicU32::new(0);
/// Последнее записанное начальное состояние LCG (режим `seed`) — для `/state`.
static RNG_SEED: AtomicU32 = AtomicU32::new(0);
/// Замороженное состояние LCG (режим `freeze`): состояние не продвигается,
/// поэтому каждый вызов возвращает детерминированную функцию своих аргументов
/// (не зависит от порядка бросков между потоками), но разные сайты ИИ получают
/// разные значения — поведение остаётся «живым».
static RNG_FREEZE: AtomicU32 = AtomicU32::new(0);

/// Если включён режим `freeze` — возвращает состояние LCG к замороженному
/// после броска (сам бросок уже отработал и вернул нужное значение).
pub(crate) fn rng_keep_frozen(this: *mut u32) {
    if RNG_PIN.load(Ordering::Relaxed) == 5 && !this.is_null() {
        // SAFETY: `this` — указатель состояния LCG, переданный игрой.
        unsafe { *this = RNG_FREEZE.load(Ordering::Relaxed) };
    }
}

/// Подмена значения `randRange` (unsigned) по режиму пина.
pub(crate) fn rng_pin(real: u32, lo: u32, hi: u32) -> u32 {
    match RNG_PIN.load(Ordering::Relaxed) {
        1 => lo,
        2 if hi >= lo => lo + (hi - lo) / 2,
        3 => hi,
        _ => real,
    }
}

/// Подмена значения `randRange` (signed) по режиму пина.
pub(crate) fn rng_pin_signed(real: i32, lo: i32, hi: i32) -> i32 {
    match RNG_PIN.load(Ordering::Relaxed) {
        1 => lo,
        2 if hi >= lo => lo + (hi - lo) / 2,
        3 => hi,
        _ => real,
    }
}

/// Подмена значения `randFloat(lo, hi)` (доля в [lo, hi)) по режиму пина.
pub(crate) fn rng_pin_float(real: f32, lo: f32, hi: f32) -> f32 {
    match RNG_PIN.load(Ordering::Relaxed) {
        1 => lo,
        2 => lo + (hi - lo) * 0.5,
        3 => hi,
        _ => real,
    }
}

/// Режим пина RNG строкой (для `/state`).
fn rng_pin_name() -> &'static str {
    match RNG_PIN.load(Ordering::Relaxed) {
        1 => "lo",
        2 => "mid",
        3 => "hi",
        4 => "seed",
        5 => "freeze",
        _ => "off",
    }
}

/// Снимок пина RNG для меню Settings: `(режим, сид)`. Режим: 0 — off, 1 — lo,
/// 2 — mid, 3 — hi, 4 — seed, 5 — freeze.
pub(crate) fn rng_pin_state() -> (u32, u32) {
    (
        RNG_PIN.load(Ordering::Relaxed),
        RNG_SEED.load(Ordering::Relaxed),
    )
}

/// Ставит режим пина RNG. Общий путь `POST /rng` и меню Settings; `seed` значим
/// для режимов `seed`/`freeze` — он применится на первом тике следующего
/// скрипта.
pub(crate) fn set_rng_pin(mode: u32, seed: u32) {
    if mode == 4 || mode == 5 {
        RNG_SEED.store(seed, Ordering::Relaxed);
        logger::log_line(&format!(
            "api: rng {} = 0x{seed:08X} (применится на первом тике следующего скрипта)",
            if mode == 5 { "freeze" } else { "seed" }
        ));
    }
    RNG_PIN.store(mode, Ordering::Relaxed);
    logger::log_line(&format!("api: rng pin = '{}'", rng_pin_name()));
}

/// Восстанавливает TAS-контролы (`/dt`, `/rng`, `/fps`) из сохранённых настроек
/// при старте мода. Идёт тем же путём, что и меню Settings: фиксированный шаг —
/// через `set_fixed_dt` (с перезахватом базы синтетических часов от текущего
/// `m_fTicks`), кап — записью периода пацера по `base_addr`.
pub(crate) fn restore_persistent_settings(base_addr: usize, map: &HashMap<String, String>) {
    use crate::settings;

    let ms = settings::get_f32(map, settings::K_FIXED_DT_MS, NOMINAL_FRAME_MS);
    let ticks = settings::get_bool(map, settings::K_SYNTH_TICKS, true);
    let fixed = settings::get_bool(map, settings::K_FIXED_DT, false);
    set_fixed_dt(base_addr, fixed, Some(ms), Some(ticks));

    set_rng_pin(
        settings::get_u32(map, settings::K_RNG_PIN, 0),
        settings::get_u32(map, settings::K_RNG_SEED, 0),
    );

    // Кап кадров пишем сразу (сеттер вернёт период пацера в поле памяти).
    set_fps_cap(
        base_addr,
        settings::get_u32(map, settings::K_FPS_CAP_MODE, 0),
        settings::get_u32(map, settings::K_FPS_CAP_VALUE, 60),
    );

    let (fps_mode, fps_value) = fps_cap_state();
    logger::log_line(&format!(
        "api: настройки восстановлены из runs.db: dt={}{} ms={ms:.3}, rng={}, fps_mode={fps_mode} fps_value={fps_value}",
        if fixed { "on" } else { "off" },
        if ticks { " (synth)" } else { "" },
        rng_pin_name(),
    ));
}

/// Сохраняет TAS-контролы (`/dt`, `/rng`, `/fps`) в БД настроек. Зовётся из
/// `HelloHud::persist_settings` при изменениях (UI) или выгрузке DLL.
pub(crate) fn save_persistent_settings(conn: &Connection) {
    use crate::settings;

    let (fixed, ms, ticks) = fixed_dt_state();
    settings::save(conn, settings::K_FIXED_DT, if fixed { "1" } else { "0" });
    settings::save(conn, settings::K_FIXED_DT_MS, &ms.to_string());
    settings::save(conn, settings::K_SYNTH_TICKS, if ticks { "1" } else { "0" });

    let (rng_mode, rng_seed) = rng_pin_state();
    settings::save(conn, settings::K_RNG_PIN, &rng_mode.to_string());
    settings::save(conn, settings::K_RNG_SEED, &rng_seed.to_string());

    let (fps_mode, fps_value) = fps_cap_state();
    settings::save(conn, settings::K_FPS_CAP_MODE, &fps_mode.to_string());
    settings::save(conn, settings::K_FPS_CAP_VALUE, &fps_value.to_string());
}

/// Очередь ввода активного скрипта для подачи из детура `updateInputUnit`, то
/// есть **по тикам симуляции** (как `PLAYBACK_FEED` у replay). Раньше кадр
/// скрипта считался в render-цикле: при 43–57 FPS кадров и 60 тиках физики один
/// и тот же кадр скрипта (прыжок 45, удар 76) попадал в разные моменты физики —
/// отсюда «то в воздухе, то на земле» и невоспроизводимость серий.
static SCRIPT_QUEUE: Mutex<VecDeque<InputOverride>> = Mutex::new(VecDeque::new());
/// Счётчик тиков симуляции: инкрементирует детур `updateInputUnit`, render по
/// нему досчитывает, сколько кадров скрипта подать.
static SIM_TICKS: AtomicU64 = AtomicU64::new(0);
/// Предел очереди кадров: страховка от накопления, если тики обгонят render.
const SCRIPT_QUEUE_MAX: usize = 8;
/// Предел кадров скрипта за один render-кадр: при 60 тиках и 40-60 FPS это
/// 1-2, больше бывает только при сбое (тогда лучше отстать, чем «промотать»).
const MAX_STEPS_PER_FRAME: usize = 4;

/// Подача ввода скрипта на текущий тик симуляции — вызывается из детура
/// `updateInputUnit`. `false` — очередь пуста (подавать нечего, вызывающий
/// применит обычный override и тем самым удержит последний ввод). Ни
/// логирования, ни работы с файлами здесь нет: в детуре это даёт рекурсию
/// access violation (см. `docs/REPLAY_FINDINGS.md`).
pub(crate) fn feed_tick(unit: *mut InputUnit) -> bool {
    SIM_TICKS.fetch_add(1, Ordering::Relaxed);
    if FIXED_DT.load(Ordering::Relaxed) {
        apply_fixed_dt();
    }
    let ov = match SCRIPT_QUEUE.lock() {
        Ok(mut q) => q.pop_front(),
        Err(_) => None,
    };
    match ov {
        Some(ov) => {
            if ov.active {
                // SAFETY: unit — указатель, который игра передала в детур updateInputUnit; валиден
                // на время вызова.
                unsafe { *unit = ov.input };
            }
            true
        }
        None => false,
    }
}

/// Сколько тиков симуляции прошло (детур `updateInputUnit`).
pub(crate) fn sim_ticks() -> u64 {
    SIM_TICKS.load(Ordering::Relaxed)
}

/// Кладёт ввод очередного кадра скрипта в очередь тиков. Тот же ввод остаётся
/// в активном override: его видит debug-панель, лог кадров, и он же служит
/// «удержанием» последнего кадра, если тиков оказалось больше, чем кадров.
fn push_script_frame(ov: InputOverride) {
    replay::set_input_override(ov);
    if let Ok(mut q) = SCRIPT_QUEUE.lock() {
        while q.len() >= SCRIPT_QUEUE_MAX {
            q.pop_front();
        }
        q.push_back(ov);
    }
}

/// Сбрасывает очередь кадров (старт нового скрипта, остановка, eject).
pub(crate) fn clear_script_queue() {
    if let Ok(mut q) = SCRIPT_QUEUE.lock() {
        q.clear();
    }
}

/// Общее состояние, разделяемое между render-потоком (пишет) и HTTP (читает).
struct SharedState {
    ring: RingBuffer,
    snapshot: StateSnapshot,
    script: Option<ScriptState>,
    start: Instant,
    frame_count: u32,
    fps: f32,
    base_addr: usize,
    /// Последний виденный счётчик тиков симуляции: по нему render считает,
    /// сколько кадров скрипта подать за прошедший кадр отрисовки.
    last_sim_tick: u64,
    next_script_id: u32,
    /// Запрос eject через `POST /eject`: HTTP-поток ставит флаг и успевает
    /// ответить, render-цикл проверяет его каждый кадр и выполняет
    /// `shutdown()` + `drmod_hudhook::eject()` (из HTTP-потока это невозможно —
    /// `shutdown()` джойнит сам себя).
    eject_requested: bool,
    /// Запрос смены подфазы через `POST /phase`: id и аргументы кладёт
    /// HTTP-поток, render-цикл вызывает движковый `changePhase`.
    phase_request: Option<PhaseRequest>,
    /// Запрос заказа подфазы через `POST /order` (штатная функция движка).
    order_request: Option<OrderRequest>,
}

/// Отложенный заказ смены подфазы (движковый `request_subphase`).
#[derive(Clone)]
pub struct OrderRequest {
    pub name: String,
    pub arg: u32,
    pub clear_event: bool,
}

/// Отложенная смена фазы/подфазы (движковый `changePhase`).
#[derive(Clone, Copy)]
pub struct PhaseRequest {
    pub id: u32,
    pub arg2: i32,
    pub arg3: i32,
    pub mode: u32,
}

/// HTTP API-сервер. Владеет потоком; `Drop`/`shutdown` останавливает поток
/// (флаг + join) и снимает override ввода — обязателен перед eject DLL.
pub struct ApiServer {
    handle: Option<std::thread::JoinHandle<()>>,
    state: Arc<Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
}

impl ApiServer {
    /// Запускает HTTP-сервер на `127.0.0.1:5223`. При неудачном bind сервер
    /// деградирует в no-op (логируется) — мод продолжает работать без API.
    pub fn new(base_addr: usize) -> Self {
        let state = Arc::new(Mutex::new(SharedState {
            ring: RingBuffer::new(RING_CAPACITY),
            snapshot: StateSnapshot::default(),
            script: None,
            start: Instant::now(),
            frame_count: 0,
            fps: 0.0,
            base_addr,
            last_sim_tick: 0,
            next_script_id: 1,
            eject_requested: false,
            phase_request: None,
            order_request: None,
        }));

        let stop = Arc::new(AtomicBool::new(false));
        let handle = match TcpListener::bind(BIND_ADDR) {
            Ok(listener) => {
                logger::log_line(&format!("api: http server on {}", BIND_ADDR));
                let state = Arc::clone(&state);
                let stop = Arc::clone(&stop);
                Some(
                    std::thread::Builder::new()
                        .name("drmod-api".into())
                        .spawn(move || api_thread(listener, state, stop))
                        .expect("api thread spawn"),
                )
            }
            Err(e) => {
                logger::log_line(&format!("api: http bind {} FAIL: {}", BIND_ADDR, e));
                None
            }
        };

        Self {
            handle,
            state,
            stop,
        }
    }

    /// Покадровый апдейт из render: продвижение скрипта, запись кадра в буфер,
    /// обновление снимка. Вызывается каждый кадр, независимо от UI.
    pub fn frame_update(
        &self,
        ui_state: &UiState,
        input: InputUnit,
        state: PlayerState,
        camera: crate::tas::types::CameraState,
        enemy: crate::tas::types::EnemyState,
    ) {
        // Общий сброс фронта ripper каждый render-кадр: флаг isKeybindPressed(11)
        // живёт ровно один игровой тик (ставится script_tick/playback/NumPad7,
        // виден игре на тике K+1, сбрасывается здесь на кадре K+1). Детур не
        // декрементит — игра вызывает isKeybindPressed(11) спорадически.
        hooks::set_ripper_frames(0);
        let mut guard = self.state.lock().unwrap();
        guard.frame_count += 1;
        let elapsed = guard.start.elapsed();
        let elapsed_ms = elapsed.as_millis() as u64;
        // Живой FPS — по кадрам кольцевого буфера за последние FPS_WINDOW_MS:
        // окно по времени, а не по числу кадров (окно в 120 кадров при 20 FPS
        // растягивается на 6 с, и цифра долго «догоняет» реальный темп).
        // Раньше это было среднее за всю сессию (`frame_count / uptime`) — при
        // снятом капе оно показывало 40 вместо ~240.
        if let Some(last) = guard.ring.frames.back() {
            let cutoff = last.t_ms.saturating_sub(FPS_WINDOW_MS);
            let mut first = last;
            for f in guard.ring.frames.iter().rev() {
                if f.t_ms < cutoff {
                    break;
                }
                first = f;
            }
            let span = last.t_ms.saturating_sub(first.t_ms);
            let frames = last.frame.saturating_sub(first.frame);
            if span > 0 && frames > 0 {
                guard.fps = frames as f32 * 1000.0 / span as f32;
            }
        }

        // Авто-стоп при loading: игрок пропал ПОСЛЕ того, как был найден, —
        // скрипт останавливается, иначе залипший override сломает
        // пересоздающегося игрока. Если скрипт стартовал в меню (игрока и не
        // было) — не останавливаем: так работают меню-скрипты (загрузка
        // сохранения, навигация в титуле) через `dik_key`.
        if !ui_state.player_found
            && let Some(s) = guard.script.as_mut()
            && s.status == ScriptStatus::Running
            && s.player_was_found
        {
            logger::log_line(&format!(
                "api: script {} '{}' stopped (player not readable)",
                s.id, s.name
            ));
            stop_script(s);
        }
        if ui_state.player_found
            && let Some(s) = guard.script.as_mut()
        {
            s.player_was_found = true;
        }

        // Продвижение активного скрипта: вычисляем InputUnit кадра и подаём
        // через override; по завершении снимаем override и keybind-эмуляцию.
        // Взведённый скрипт (Armed) стартует, когда игрок попадает в зону
        // триггера — первый тик выполняется со следующего кадра (как при
        // запуске через HTTP).
        let base_addr = guard.base_addr;
        // Сколько кадров скрипта подать за этот render-кадр. В геймплее — по
        // числу прошедших тиков симуляции (детур `updateInputUnit`): только так
        // кадр скрипта совпадает с тиком физики и тайминги не зависят от FPS.
        // В меню/загрузке тиков нет (детур там не вызывается) — по одному кадру
        // за кадр отрисовки, как было, иначе скрипт меню/рестарта встал бы.
        let steps = if ui_state.menu_status.is_in_game() {
            let now = sim_ticks();
            let elapsed = now.saturating_sub(guard.last_sim_tick);
            guard.last_sim_tick = now;
            (elapsed as usize).min(MAX_STEPS_PER_FRAME)
        } else {
            1
        };
        let script_phase = guard.script.as_ref().map(|s| script_phase_name(s.status));
        let script_id = if let Some(s) = guard.script.as_mut() {
            if s.status == ScriptStatus::Restarting {
                // Фаза рестарта: подаём меню-ввод, пока не начался loading
                // (миссия реально перезагрузилась) — только тогда переходим к
                // командам пользователя. Иначе триггер сработал бы по старой
                // позиции игрока (он мог стоять в зоне спавна) и прогон был бы
                // невалидным, а скрипт снялся бы авто-стопом на loading.
                let ov = script_tick(s, base_addr, &enemy, state.pos, state.velocity[1]);
                replay::set_input_override(ov);
                let loading = !ui_state.player_found;
                let timeout = s.frame >= s.total_frames + RESTART_LOADING_WAIT;
                if loading || timeout {
                    replay::set_input_override(InputOverride::default());
                    hooks::clear_keybind_emulation();
                    if let Some(next) = s.pending.take() {
                        s.fired_at = ScriptState::new_fired(&next.commands);
                        s.commands = next.commands;
                        s.total_frames = next.total_frames;
                        s.frame = 0;
                        s.status = if loading {
                            next.status
                        } else {
                            // loading не наступил — рестарт не сработал
                            // (курсор не на пункте Restart, нет фокуса окна)
                            logger::log_line(&format!(
                                "api: script {} '{}' рестарт не сработал: loading не наступил",
                                s.id, s.name
                            ));
                            ScriptStatus::Stopped
                        };
                        logger::log_line(&format!(
                            "api: script {} '{}' restart done -> {:?} (loading={})",
                            s.id, s.name, next.status, loading
                        ));
                    } else {
                        s.status = ScriptStatus::Done;
                    }
                }
                Some(s.id)
            } else if s.status == ScriptStatus::Running {
                // Кадры скрипта кладём в очередь тиков: детур `updateInputUnit`
                // заберёт по одному за тик симуляции (`api::feed_tick`), поэтому
                // кадр скрипта = тик физики.
                for _ in 0..steps {
                    let ov = script_tick(s, base_addr, &enemy, state.pos, state.velocity[1]);
                    push_script_frame(ov);
                    if s.status != ScriptStatus::Running {
                        break;
                    }
                }
                if s.status == ScriptStatus::Done {
                    // Последние кадры уже не нужны: снимаем override, чистим
                    // очередь и keybind-эмуляцию.
                    replay::set_input_override(InputOverride::default());
                    clear_script_queue();
                    hooks::clear_keybind_emulation();
                    logger::log_line(&format!("api: script {} '{}' done", s.id, s.name));
                }
                Some(s.id)
            } else if s.status == ScriptStatus::Armed {
                // Тиковый триггер (`trigger.ticks`): считаем тики симуляции в
                // геймплее (в меню/загрузке тиков нет) и стартуем ровно через
                // N — фаза врага тогда одинаковая от прогона к прогону.
                // Позиционный триггер оставлен как раньше.
                let mut started = false;
                if let Some(n) = s.trigger_ticks {
                    // Считаем тики только в геймплее: в загрузке тиков нет, а
                    // при `ticks=0` скрипт иначе стартовал бы прямо в loading
                    // (и его снял бы авто-стоп «player not readable»).
                    if ui_state.menu_status.is_in_game() && ui_state.player_found {
                        s.armed_ticks = s.armed_ticks.saturating_add(steps as u64);
                        started = s.armed_ticks >= n;
                    }
                } else if let Some(target) = s.trigger {
                    started = segment::in_zone(ui_state.position, target);
                }
                if started {
                    s.status = ScriptStatus::Running;
                    s.frame = 0;
                    hooks::clear_keybind_emulation();
                    logger::log_line(&format!(
                        "api: script {} '{}' trigger -> started",
                        s.id, s.name
                    ));
                }
                None
            } else {
                None
            }
        } else {
            None
        };

        // Headless-прогон: если скрипт доиграл, мод сам возвращает рендер и кап
        // (`POST /render {"headless": true}`) — клиенту не нужно помнить про
        // reset, и игра не останется без отрисовки на ускоренном прогоне.
        headless_service(base_addr, guard.script.as_ref().map(|s| s.status));

        // Дельта кадра из cSlowRateManager: если включён фиксированный тик, тут
        // видно, осталась ли наша запись (номинал 16.667 / 1.0) или движок
        // перезаписал её своей измеренной после нас.
        let srm = base_addr + SLOW_RATE_MANAGER;
        // SAFETY: SLOW_RATE_MANAGER — RVA в образе игры; читается из render-цикла, когда база
        // модуля выставлена.
        let (dt_frame_ms, dt_rate) = unsafe {
            (
                *((srm + SRM_TICK_DIFF) as *const f32),
                *((srm + SRM_TICK_RATE) as *const f32),
            )
        };

        guard.snapshot = StateSnapshot {
            t_ms: elapsed_ms,
            mission_id: ui_state.mission_id,
            mission_name: ui_state.mission_name.clone(),
            menu_status: ui_state.menu_status.name().to_string(),
            player_found: ui_state.player_found,
            pos: state.pos,
            rot: state.rotation,
            vel: state.velocity,
            hp: state.hp,
            r_anim: state.r_anim,
            ripper: state.ripper_enabled,
            blade: state.blade_mode_type,
            camera_pos: camera.pos,
            camera_look_at: camera.look_at,
            camera_roll: camera.roll,
            dt_frame_ms,
            dt_rate,
        };

        // Keybind-ввод за этот кадр забираем всегда (даже когда игрок не читается), иначе
        // накопленный сэмпл «протечёт» в следующий кадр.
        let (keybind_down, keybind_pressed) = hooks::take_keybind_frame();

        if ui_state.player_found {
            let frame_count = guard.frame_count;
            // Ripper is the only toggle with two input paths: the keybind 11 edge (the R key,
            // caught by the `isKeybindPressed` detour) and the console L3+R3 combo the game reads
            // straight from `InputUnit` (RVA 0x8106AD) — the latter never produces a keybind
            // edge. Both fold into one event; otherwise a pad toggle shows up neither in the log
            // ring nor in a `.tas`.
            let ripper_by_pad = addresses::input_bits::ripper_stick_combo(
                input.buttons_down,
                input.buttons_pressed,
            );
            let ripper_pressed = ripper_by_pad
                || keybind_pressed & (1u32 << addresses::KEYBIND_RIPPERMODE as u32) != 0;
            if ripper_pressed {
                logger::log_line(&format!(
                    "ripper: {} -> toggle (ripper_enabled={})",
                    if ripper_by_pad { "L3+R3" } else { "keybind 11" },
                    state.ripper_enabled
                ));
            }
            let fed = replay::input_override();
            let (fed_down, fed_pressed, fed_left) = (
                fed.input.buttons_down,
                fed.input.buttons_pressed,
                fed.input.left_stick,
            );
            drop(fed);
            guard.ring.push(LogFrame {
                t_ms: elapsed_ms,
                frame: frame_count,
                script_id,
                script_phase,
                enemy,
                menu_status: ui_state.menu_status.name(),
                menu_status_raw: ui_state.menu_status_raw,
                fed_down_bits: fed_down,
                fed_pressed_bits: fed_pressed,
                fed_left_stick: fed_left,
                keybind_down_bits: keybind_down,
                keybind_pressed_bits: keybind_pressed,
                pos: state.pos,
                rot: state.rotation,
                vel: state.velocity,
                hp: state.hp,
                r_anim: state.r_anim,
                ripper: state.ripper_enabled,
                ripper_pressed,
                blade: state.blade_mode_type,
                camera_pos: camera.pos,
                camera_look_at: camera.look_at,
                camera_roll: camera.roll,
                input,
            });
        }
    }

    /// Активен ли скрипт (выполняется или взведён с триггером). Используется,
    /// чтобы debug-инжекция/record/playback не вмешивались в ввод, которым
    /// управляет API-скрипт: взведённый скрипт вот-вот стартует, и параллельный
    /// playback конфликтовал бы за override. В release вызывается только извне
    /// (HTTP) — отсюда allow.
    #[allow(dead_code)]
    pub fn is_script_active(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .script
            .as_ref()
            .is_some_and(|s| s.status.is_active())
    }

    /// Выполняется ли скрипт прямо сейчас (фаза `running`, а не `restarting`/
    /// `armed`): по этому гейту читаются тяжёлые/опасные данные (враг).
    pub fn is_script_running(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .script
            .as_ref()
            .is_some_and(|s| s.status == ScriptStatus::Running)
    }

    /// Запрошен ли eject через `POST /eject`. Проверяется в render-цикле
    /// каждый кадр; при `true` render выполняет `shutdown()` + `eject()`.
    pub fn eject_requested(&self) -> bool {
        self.state.lock().unwrap().eject_requested
    }

    /// Запрос eject из UI (кнопка «Выход / Выгрузить DLL»): ставит тот же
    /// флаг, что и `POST /eject` — render-цикл выполняет выгрузку в конце
    /// кадра. Единый путь для кнопки и HTTP.
    pub fn request_eject(&self) {
        self.state.lock().unwrap().eject_requested = true;
    }

    /// Забирает (и очищает) отложенный запрос смены фазы.
    pub fn take_phase_request(&self) -> Option<PhaseRequest> {
        self.state.lock().unwrap().phase_request.take()
    }

    /// Забирает (и очищает) отложенный заказ смены подфазы.
    pub fn take_order_request(&self) -> Option<OrderRequest> {
        self.state.lock().unwrap().order_request.take()
    }

    /// Запускает встроенный скрипт NumPad4 (run-jump-attack) — тот же механизм,
    /// что и `POST /script/run`. Игнорируется, если другой скрипт уже активен.
    /// В release вызывается только извне (HTTP) — отсюда allow.
    #[allow(dead_code)]
    pub fn start_builtin_script(&self) {
        let req = match parse_script(BUILTIN_SCRIPT) {
            Ok(v) => v,
            Err(e) => {
                logger::log_line(&format!("api: builtin script parse FAIL: {}", e));
                return;
            }
        };
        let mut guard = self.state.lock().unwrap();
        if guard.script.as_ref().is_some_and(|s| s.status.is_active()) {
            logger::log_line("api: builtin script ignored (another script active)");
            return;
        }
        let id = guard.next_script_id;
        guard.next_script_id += 1;
        let total_frames = req
            .commands
            .iter()
            .map(|c| c.t + c.duration)
            .max()
            .unwrap_or(0);
        hooks::clear_keybind_emulation();
        clear_script_queue();
        guard.script = Some(ScriptState {
            id,
            name: req.name.clone(),
            text: None,
            fired_at: ScriptState::new_fired(&req.commands),
            commands: req.commands,
            frame: 0,
            status: ScriptStatus::Running,
            total_frames,
            trigger: None,
            trigger_ticks: None,
            armed_ticks: 0,
            pending: None,
            player_was_found: false,
        });
        logger::log_line(&format!(
            "api: builtin script {} '{}' started ({} frames)",
            id, req.name, total_frames
        ));
    }

    /// Останавливает HTTP-поток и снимает override ввода. Вызывается перед
    /// `drmod_hudhook::eject()` и в `Drop` — без этого поток останется висеть
    /// на выгруженном коде DLL, а игра — с залипшим вводом.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        replay::set_input_override(InputOverride::default());
        hooks::clear_keybind_emulation();
        if let Ok(mut guard) = self.state.lock()
            && let Some(s) = guard.script.as_mut()
            && s.status.is_active()
        {
            s.status = ScriptStatus::Stopped;
        }
        logger::log_line("api: http server stopped");
    }
}

impl Drop for ApiServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Цикл HTTP-потока: неблокирующий accept + опрос stop-флага. Поток выходит
/// максимум через ACCEPT_POLL_MS после shutdown (или после текущего
/// соединения, ограниченного IO_TIMEOUT) — join в shutdown() не виснет.
fn api_thread(listener: TcpListener, state: Arc<Mutex<SharedState>>, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Принятый сокет должен быть блокирующим: под Wine он наследует
                // nonblocking от listener'а, и `read` в handle_connection до
                // прихода запроса успевает вернуть WouldBlock — соединение
                // закрывается без ответа (`Peer disconnected` в клиенте). На
                // Windows это тоже защищает от гонки accept/первого read.
                let _ = stream.set_nonblocking(false);
                // Таймауты на сокете: клиент, который не читает ответ или не
                // досылает тело, не может заблокировать поток навсегда.
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                handle_connection(stream, &state);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(ACCEPT_POLL_MS));
            }
            Err(_) => break,
        }
    }
}

/// Обслуживает одно соединение: читает заголовки и тело, маршрутизирует,
/// пишет ответ и закрывает соединение (Connection: close — без keep-alive,
/// висящих соединений не остаётся).
fn handle_connection(mut stream: TcpStream, state: &Arc<Mutex<SharedState>>) {
    // Читаем заголовки до \r\n\r\n (лимит MAX_HEADER_BYTES).
    let mut buf = [0u8; 2048];
    let mut head = Vec::new();
    let header_end = loop {
        if let Some(p) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        if head.len() > MAX_HEADER_BYTES {
            respond(
                &mut stream,
                400,
                &Response::Error(ErrorResponse {
                    error: "headers too large".into(),
                }),
            );
            return;
        }
        match stream.read(&mut buf) {
            Ok(0) => return, // клиент закрыл соединение
            Ok(n) => head.extend_from_slice(&buf[..n]),
            Err(_) => return, // таймаут/ошибка — бросаем соединение
        }
    };

    // Первая строка: METHOD SP TARGET SP HTTP/x.y.
    let head_str = String::from_utf8_lossy(&head[..header_end]);
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();

    // Content-Length и Transfer-Encoding из заголовков.
    let mut content_length = 0usize;
    let mut chunked = false;
    let mut gzipped = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = !value.eq_ignore_ascii_case("identity");
            } else if name.eq_ignore_ascii_case("content-encoding") {
                // Поддерживается только gzip; `identity` — как отсутствие.
                if value.eq_ignore_ascii_case("gzip") || value.eq_ignore_ascii_case("x-gzip") {
                    gzipped = true;
                } else if value.eq_ignore_ascii_case("identity") {
                    gzipped = false;
                } else {
                    respond(
                        &mut stream,
                        415,
                        &Response::Error(ErrorResponse {
                            error: format!("unsupported content-encoding: {value}"),
                        }),
                    );
                    return;
                }
            }
        }
    }
    if chunked {
        respond(
            &mut stream,
            400,
            &Response::Error(ErrorResponse {
                error: "chunked transfer not supported".into(),
            }),
        );
        return;
    }
    if content_length > MAX_BODY_BYTES as usize {
        respond(
            &mut stream,
            413,
            &Response::Error(ErrorResponse {
                error: "body too large".into(),
            }),
        );
        return;
    }

    // Тело: остаток после заголовков (мог прийти в том же пакете) +
    // дозапись до Content-Length.
    let mut body_bytes = head[header_end..].to_vec();
    let mut remaining = content_length.saturating_sub(body_bytes.len());
    while remaining > 0 {
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let take = n.min(remaining);
                body_bytes.extend_from_slice(&buf[..take]);
                remaining -= take;
            }
            Err(_) => return,
        }
    }
    let body = if gzipped {
        match gunzip_limited(&body_bytes, MAX_INFLATED_BYTES as usize) {
            Ok(inflated) => String::from_utf8_lossy(&inflated).into_owned(),
            Err(err) => {
                let code = if err == InflateError::TooLarge {
                    413
                } else {
                    400
                };
                let message = if err == InflateError::TooLarge {
                    "inflated body too large".to_string()
                } else {
                    format!("gzip: {err:?}")
                };
                respond(
                    &mut stream,
                    code,
                    &Response::Error(ErrorResponse { error: message }),
                );
                return;
            }
        }
    } else {
        String::from_utf8_lossy(&body_bytes).into_owned()
    };

    let (code, value) = route(&method, &target, &body, state);
    respond(&mut stream, code, &value);
}

/// Почему не удалось распаковать gzip-тело.
#[derive(PartialEq, Debug)]
enum InflateError {
    /// Данные не gzip или повреждены.
    BadData,
    /// Распакованное тело превысило лимит (защита от «zip-бомбы»).
    TooLarge,
}

/// Распаковывает gzip-тело, не позволяя ему вырасти выше `limit`.
///
/// Читает поток порциями и обрывается, как только распакованного стало больше
/// лимита: `read_to_end` на «бомбе» съел бы всю память 32-битного процесса.
fn gunzip_limited(data: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
    let mut decoder = flate2::read::GzDecoder::new(data);
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Err(InflateError::BadData),
        };
        if out.len() + n > limit {
            return Err(InflateError::TooLarge);
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

/// Маршрутизация по (метод, путь). Возвращает (код, JSON-тело ответа).
fn route(
    method: &str,
    target: &str,
    body: &str,
    state: &Arc<Mutex<SharedState>>,
) -> (u16, Response) {
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    match (method, path) {
        ("GET", "/health") => (200, Response::Health(health_json(state))),
        ("GET", "/state") => (200, Response::State(Box::new(state_json(state)))),
        ("POST", "/script/run") => handle_script_run(body, state),
        ("POST", "/script/run.tas") => handle_script_run_tas(body, state),
        ("POST", "/script/stop") => handle_script_stop(state),
        ("POST", "/eject") => handle_eject(state),
        ("POST", "/phase") => handle_phase(body, state),
        ("POST", "/order") => handle_order(body, state),
        ("POST", "/dt") => handle_dt(body, state),
        ("POST", "/fps") => handle_fps(body, state),
        ("POST", "/rng") => handle_rng(body),
        ("POST", "/render") => handle_render(body, state),
        #[cfg(debug_assertions)]
        ("GET", "/watch") => (200, Response::Watch(watch_json())),
        #[cfg(debug_assertions)]
        ("POST", "/watch") => handle_watch(body),
        ("GET", path) if path.starts_with("/script/") && path.ends_with(".tas") => {
            handle_script_get_tas(path, state)
        }
        ("GET", path) if path.starts_with("/script/") => handle_script_get(path, state),
        ("GET", "/logs") => handle_logs(query, state),
        ("GET", "/logs.tas") => handle_logs_tas(query, state),
        _ => (
            404,
            Response::Error(ErrorResponse {
                error: "not found".into(),
            }),
        ),
    }
}

/// `GET /health` — живость, версия, base_addr, uptime.
fn health_json(state: &Arc<Mutex<SharedState>>) -> HealthResponse {
    let guard = state.lock().unwrap();
    HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        base_addr: format!("0x{:08X}", guard.base_addr),
        uptime_ms: guard.start.elapsed().as_millis() as u64,
    }
}

/// `GET /state` — текущий снимок игры + статус скрипта + fps.
fn state_json(state: &Arc<Mutex<SharedState>>) -> StateResponse {
    let guard = state.lock().unwrap();
    let s = &guard.snapshot;
    let script = guard.script.as_ref().map(|sc| ScriptStatusJson {
        id: sc.id,
        name: sc.name.clone(),
        status: sc.status,
        frame: sc.frame,
        total_frames: sc.total_frames,
    });
    StateResponse {
        t_ms: s.t_ms,
        mission_id: s.mission_id,
        mission_name: s.mission_name.clone(),
        menu_status: s.menu_status.clone(),
        player: PlayerSnapshot {
            found: s.player_found,
            pos: s.pos,
            rot: s.rot,
            vel: s.vel,
            hp: s.hp,
            r_anim: s.r_anim,
            ripper: s.ripper,
            blade: s.blade,
        },
        camera: CameraSnapshot {
            pos: s.camera_pos,
            look_at: s.camera_look_at,
            rot: camera_angles(s.camera_pos, s.camera_look_at, s.camera_roll),
        },
        script,
        fps: guard.fps,
        sim_ticks: sim_ticks(),
        dt: DtSnapshot {
            fixed: FIXED_DT.load(Ordering::Relaxed),
            fixed_ms: f32::from_bits(FIXED_DT_MS_BITS.load(Ordering::Relaxed)),
            frame_ms: s.dt_frame_ms,
            rate: s.dt_rate,
            frames: SYNTH_FRAMES.load(Ordering::Relaxed),
            synth_ticks_ms: f32::from_bits(SYNTH_LAST_TICKS_BITS.load(Ordering::Relaxed)),
            synth_base_ms: f32::from_bits(SYNTH_BASE_TICKS_BITS.load(Ordering::Relaxed)),
            ticks: SYNTH_TICKS.load(Ordering::Relaxed),
        },
        rng_pin: rng_pin_name().to_string(),
        rng_seed: RNG_SEED.load(Ordering::Relaxed),
        cutscene_skip: crate::game::cutscene_skip_status().to_string(),
        intro_skip: if crate::game::intro_skip::enabled() {
            "on".to_string()
        } else {
            "off".to_string()
        },
        fps_cap: FpsCapSnapshot {
            cap: fps_cap_name(),
            limit: fps_cap_limit(guard.base_addr),
        },
        render: render_json(),
    }
}

/// Снимок выключателей отрисовки (`POST /render`) — общий для `/state` и ответа
/// самой ручки.
fn render_json() -> RenderSnapshot {
    let (skip_overlay, skip_present, skip_draw) = crate::render_hooks::state();
    let (headless, hold) = headless_state();
    RenderSnapshot {
        skip_overlay,
        skip_present,
        skip_draw,
        draw_hooked: crate::render_hooks::draw_hooked(),
        headless,
        hold,
    }
}

/// `POST /render` — headless-прогон (`docs/HEADLESS.md`): снять отрисовку,
/// не теряя логику кадра. Логика мода (скрипты, запись/воспроизведение,
/// трекинг сегмента) живёт в `render`, который вызывается из хука `Present`, а
/// главный цикл игры делает **одну итерацию = один тик симуляции**, поэтому
/// «headless» тут не отдельный процесс, а выключатели отрисовки:
///
/// * `{"headless": true}` — **рабочий режим прогона**: снять overlay и
///   заглушки отрисовки геометрии игры **и** кап кадров (`/fps` → `off`); по
///   концу прогона скрипта мод сам вернёт рендер и прежний кап
///   (`headless_service`). Без снятого капа прогон упирается в пацер игры, без
///   заглушек остаётся CPU-часть отрисовки. `Present` в этом режиме не
///   снимается: выигрыша он не даёт, а вместе с заглушками роняет игру
///   (`docs/HEADLESS.md` §5);
/// * `{"headless": true, "hold": true}` — то же, но без авто-возврата: нужен
///   сериям прогонов (клиент вернёт сам, `{"reset": true}`);
/// * гранулярные `{"skip_overlay": true}`, `{"skip_present": true}`,
///   `{"skip_draw": true}` — по одному выключателю для замеров; кап не трогают:
///   * `skip_overlay` — overlay мода (окна и 3D-маркеры) не строится и не
///     рисуется;
///   * `skip_present` — настоящий `Present` не вызывается (кадр не выводится).
///     ⚠️ Экспериментальный: сам по себе безопасен, но **вместе со
///     `skip_draw` роняет игру** (AV в `d3d9.dll`), а выигрыша не даёт;
///   * `skip_draw` — заглушки на `DrawPrimitive*` устройства: игра проходит
///     весь кадровый код, но GPU не считает геометрию (ставятся лениво, из
///     render-цикла);
/// * `{"reset": true}` — вернуть всё сейчас (скипы и, если шёл headless-прогон,
///   прежний кап).
///
/// Скорость прогона мерить по `dt.frames` / `sim_ticks` в `/state` (кадров в
/// секунду = тиков в секунду: одна итерация главного цикла = один тик).
fn handle_render(body: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    #[derive(Deserialize)]
    struct Req {
        skip_overlay: Option<bool>,
        skip_present: Option<bool>,
        skip_draw: Option<bool>,
        /// Headless-прогон: скипы + снятый кап + авто-возврат по концу прогона.
        headless: Option<bool>,
        /// Только с `headless`: не возвращать автоматически (клиент вернёт сам).
        hold: Option<bool>,
        /// Вернуть обычную отрисовку (перекрывает остальные поля).
        reset: Option<bool>,
    }
    let req: Req = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!(
                        "bad body: {e} (ожидается {{\"headless\": true}} или {{\"reset\": true}})"
                    ),
                }),
            );
        }
    };
    let base_addr = {
        let guard = state.lock().unwrap();
        guard.base_addr
    };
    if req.reset.unwrap_or(false) {
        finish_headless(base_addr, "reset");
        return (200, Response::Render(render_json()));
    }
    if let Some(on) = req.headless {
        set_headless(base_addr, on, req.hold.unwrap_or(false));
        return (200, Response::Render(render_json()));
    }
    if req.skip_overlay.is_none() && req.skip_present.is_none() && req.skip_draw.is_none() {
        return (
            400,
            Response::Error(ErrorResponse {
                error: "нет полей: ожидается headless/reset или хотя бы одно из \
                        skip_overlay/skip_present/skip_draw"
                    .into(),
            }),
        );
    }
    // Гранулярные выключатели: headless-прогон при этом не трогаем — иначе
    // ручной флаг отключил бы авто-возврат капа.
    crate::render_hooks::set_skip(req.skip_overlay, req.skip_present, req.skip_draw);
    let (skip_overlay, skip_present, skip_draw) = crate::render_hooks::state();
    logger::log_line(&format!(
        "api: render skip: overlay={skip_overlay} present={skip_present} draw={skip_draw}"
    ));
    (200, Response::Render(render_json()))
}

/// `POST /dt` — включить/выключить фиксированный шаг времени движка.
/// Тело: `{"fixed": true}` или `{"fixed": true, "ms": 17.5}`. Адрес менеджера
/// считаем от `base_addr` состояния; при выключении движок сам вернётся к
/// измеренной дельте (перестаём трогать его поля). Шаг подаётся после
/// `cSlowRateManager::updateFrameTime` (хук `FRAME_TIME_UPDATE`): и
/// `m_fTickDifference`, и часы `m_fTicks` становятся линейными 1/60.
fn handle_dt(body: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    #[derive(Deserialize)]
    struct Req {
        fixed: bool,
        /// Дельта кадра в мс: номинал движка 16.667, при 57 FPS реальная
        /// средняя ~17.5 (по ней физика и шла до фиксации).
        ms: Option<f32>,
        /// Вести синтетические часы `m_fTicks` (по умолчанию да) — A/B-ручка:
        /// `false` оставляет фиксированную дельту (стабильная физика), но
        /// анимация снова идёт по реальному времени движка.
        ticks: Option<bool>,
    }
    let req: Req = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!("bad body: {e} (ожидается {{\"fixed\": true, \"ms\": 17.5}})"),
                }),
            );
        }
    };
    if let Some(ms) = req.ms
        && !(1.0..=1000.0).contains(&ms)
    {
        return (
            400,
            Response::Error(ErrorResponse {
                error: format!("ms={ms} вне разумного диапазона 1..1000"),
            }),
        );
    }
    let base_addr = {
        let guard = state.lock().unwrap();
        guard.base_addr
    };
    set_fixed_dt(base_addr, req.fixed, req.ms, req.ticks);
    let addr = base_addr + SLOW_RATE_MANAGER;
    let ms = f32::from_bits(FIXED_DT_MS_BITS.load(Ordering::Relaxed));
    let ticks = SYNTH_TICKS.load(Ordering::Relaxed);
    logger::log_line(&format!(
        "api: fixed dt {} ({ms} мс, синтетические часы {}, cSlowRateManager=0x{addr:08X})",
        if req.fixed { "on" } else { "off" },
        if ticks { "вкл" } else { "выкл" }
    ));
    (
        200,
        Response::Dt(DtResponse {
            fixed: req.fixed,
            ms,
            ticks,
            addr: format!("0x{addr:08X}"),
        }),
    )
}

/// `POST /fps` — кап кадров (пацер движка). Тело: `{"cap": "off"}` — снять кап
/// совсем, `{"cap": "game"}` — вернуть кап игры, `{"fps": 120}` — свой лимит.
/// Период пишется в `FRAME_PACER_PERIOD` (единицы 3·мс: 3000/fps) **каждый
/// кадр** из render-цикла — движок перезаписывает поле при смене режима
/// (меню ↔ бой). Смысл режима «off»: при фиксированном шаге (`POST /dt`)
/// каждый кадр = ровно 1/60 с симуляции, поэтому на FPS выше 60 игра начинает
/// идти быстрее реального времени (ускорение прогонов TAS-скриптов). Режим и
/// действующий лимит видны в `/state` → `fps_cap`.
fn handle_fps(body: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    #[derive(Deserialize)]
    struct Req {
        /// `"off"` — снять кап, `"game"` — как в игре. По умолчанию (без поля) —
        /// «как в игре».
        cap: Option<String>,
        /// Свой лимит кадров/с (1..1000); перекрывает `cap`.
        fps: Option<u32>,
    }
    let req: Req = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!(
                        "bad body: {e} (ожидается {{\"cap\": \"off\"}} или {{\"fps\": 120}})"
                    ),
                }),
            );
        }
    };
    let (mode, value) = if let Some(fps) = req.fps {
        if !(1..=1000).contains(&fps) {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!("fps={fps} вне диапазона 1..1000"),
                }),
            );
        }
        (2u32, fps)
    } else {
        match req.cap.as_deref() {
            Some("off") | Some("uncapped") => (1, FPS_CAP_VALUE.load(Ordering::Relaxed)),
            None | Some("game") => (0, FPS_CAP_VALUE.load(Ordering::Relaxed)),
            Some(other) => {
                return (
                    400,
                    Response::Error(ErrorResponse {
                        error: format!("cap=\"{other}\" неизвестен (off | game)"),
                    }),
                );
            }
        }
    };
    let base_addr = {
        let guard = state.lock().unwrap();
        guard.base_addr
    };
    let period = set_fps_cap(base_addr, mode, value);
    let addr = base_addr + FRAME_PACER_PERIOD;
    logger::log_line(&format!(
        "api: fps cap = {} (период {period} ед. 3·мс, адрес 0x{addr:08X})",
        fps_cap_name()
    ));
    (
        200,
        Response::Fps(FpsResponse {
            cap: fps_cap_name(),
            limit: fps_cap_limit(base_addr),
            period,
            addr: format!("0x{addr:08X}"),
        }),
    )
}

/// `POST /rng` — пин/сид возвращаемого значения `randRange`/`randFloat`
/// (решения ИИ врага). Тело: `{"pin": "off"|"lo"|"mid"|"hi"}` — подмена
/// значения; `{"pin": "seed", "seed": N}` — записать фиксированное состояние
/// LCG (`base + 0x19D0814`) **на первом тике следующего скрипта** (точка
/// детерминирована; запись из HTTP-потока дрожит по числу бросков). Состояние
/// LCG при константном пине продолжает крутиться оригиналом — прочие
/// потребители RNG не страдают.
fn handle_rng(body: &str) -> (u16, Response) {
    #[derive(Deserialize)]
    struct Req {
        pin: String,
        /// Начальное состояние LCG для режима `seed`.
        seed: Option<u32>,
    }
    let req: Req = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!(
                        "bad body: {e} (ожидается {{\"pin\": \"off|lo|mid|hi|seed\"}} \
                         или {{\"pin\": \"seed\", \"seed\": N}})"
                    ),
                }),
            );
        }
    };
    let mode = match req.pin.as_str() {
        "off" => 0,
        "lo" => 1,
        "mid" => 2,
        "hi" => 3,
        "seed" => 4,
        "freeze" => 5,
        other => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!("unknown pin '{other}' (off|lo|mid|hi|seed|freeze)"),
                }),
            );
        }
    };
    set_rng_pin(mode, req.seed.unwrap_or(1));
    (
        200,
        Response::Rng(RngResponse {
            pin: rng_pin_name().into(),
        }),
    )
}

/// `GET/POST /watch` — аппаратная точка останова на запись в поле игры
/// (debug-only). Тело POST: `{"on": true, "enemy": true}` — поле анимации
/// ближайшего врага (`Behavior+0x618`), или `{"on": true, "addr": "0x..."}` —
/// произвольный адрес (запись 4 байт); `{"on": false}` — снять. Срабатывание
/// ловит VEH (`lib.rs`) и запоминает `Eip` писателя; статус — `GET /watch`.
#[cfg(debug_assertions)]
fn watch_json() -> WatchResponse {
    use crate::tas::watch;
    WatchResponse {
        armed: watch::is_armed(),
        addr: format!("0x{:08X}", watch::watch_addr()),
        threads: watch::armed_threads(),
        total: watch::total(),
        hits: watch::hits()
            .iter()
            .map(|(eip, caller, chain)| {
                let ch: Vec<String> = chain.iter().map(|c| format!("0x{c:08X}")).collect();
                format!("0x{eip:08X} <- 0x{caller:08X} | {}", ch.join(" "))
            })
            .collect(),
    }
}

/// `POST /watch` — взвести/снять точку (обрабатывается в render-цикле).
#[cfg(debug_assertions)]
fn handle_watch(body: &str) -> (u16, Response) {
    use crate::tas::watch;

    #[derive(Deserialize)]
    struct Req {
        on: bool,
        #[serde(default)]
        enemy: bool,
        /// Смещение от Behavior ближайшего врага (по умолчанию — поле
        /// анимации, `+0x618`): напр. `"0x1744"` — поле ИИ.
        off: Option<String>,
        addr: Option<String>,
    }
    let req: Req = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!(
                        "bad body: {e} (ожидается {{\"on\": true, \"enemy\": true, \
                         \"off\": \"0x1744\"}} или {{\"on\": true, \"addr\": \"0x...\"}})"
                    ),
                }),
            );
        }
    };
    if req.on {
        let addr = if req.enemy {
            let base = watch::enemy_behavior();
            let off = req
                .off
                .as_deref()
                .map(|s| s.trim_start_matches("0x"))
                .filter(|s| !s.is_empty())
                .and_then(|s| usize::from_str_radix(s, 16).ok())
                .unwrap_or(watch::ENEMY_ANIM_OFFSET);
            if base == 0 { 0 } else { base + off }
        } else {
            req.addr
                .as_deref()
                .map(|s| s.trim_start_matches("0x"))
                .filter(|s| !s.is_empty())
                .and_then(|s| usize::from_str_radix(s, 16).ok())
                .unwrap_or(0)
        };
        if addr == 0 {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: "addr=0: укажите enemy:true (нужен враг в кадре) или addr".into(),
                }),
            );
        }
        watch::request_arm(addr);
    } else {
        watch::request_disarm();
    }
    (200, Response::Watch(watch_json()))
}

/// `POST /script/run` — запуск скрипта из JSON-тела.
fn handle_script_run(body: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let req = match parse_script(body) {
        Ok(v) => v,
        Err(e) => return (400, Response::Error(ErrorResponse { error: e })),
    };
    start_script(req, script_text(body), state)
}

/// `.tas`-текст JSON-тела, если оно выразимо текстом: ценность для read-back
/// `GET /script/{id}.tas`. `None` для скрипта, которому нужен JSON
/// (`when_enemy`, `raw_key`, `dik_key`).
fn script_text(json: &str) -> Option<String> {
    let document = drmod_script::json::read(json).ok()?;
    drmod_script::dsl::write(&document).ok()
}

/// `POST /script/run.tas` — тот же запуск, но тело скрипта — текст DSL.
///
/// Парсер называет строку и кадр в ошибке (`frame_aware`), а дальше идёт общий
/// путь: документ пишется в JSON (контракт редактора) и принимается тем же
/// `parse_script`, что и JSON-тело.
fn handle_script_run_tas(body: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let document = match drmod_script::dsl::parse(body) {
        Ok(document) => document,
        Err(refused) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: refused.frame_aware(),
                }),
            );
        }
    };

    let text = drmod_script::dsl::write(&document).unwrap_or_else(|_| body.to_owned());
    let json = match drmod_script::json::write(&document) {
        Ok(json) => json,
        Err(refused) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: refused.frame_aware(),
                }),
            );
        }
    };
    let req = match parse_script(&json) {
        Ok(req) => req,
        Err(error) => return (400, Response::Error(ErrorResponse { error })),
    };

    start_script(req, Some(text), state)
}

/// Запускает разобранный скрипт (общий путь `/script/run` и `/script/run.tas`),
/// запоминая его `.tas`-текст для read-back.
fn start_script(
    req: ScriptRequest,
    text: Option<String>,
    state: &Arc<Mutex<SharedState>>,
) -> (u16, Response) {
    if let Some(t) = &req.trigger
        && t.pos.is_none()
        && t.ticks.is_none()
    {
        return (
            400,
            Response::Error(ErrorResponse {
                error: "trigger: нужен pos (зона) или ticks (тиков после взвода)".into(),
            }),
        );
    }
    let mut guard = state.lock().unwrap();
    if guard.script.as_ref().is_some_and(|s| s.status.is_active()) {
        let s = guard.script.as_ref().unwrap();
        return (
            409,
            Response::Error(ErrorResponse {
                error: format!("script already active: id={} name={}", s.id, s.name),
            }),
        );
    }
    let id = guard.next_script_id;
    guard.next_script_id += 1;
    // С рестартом: первая фаза — меню паузы (pause → стрелки → confirm), после
    // неё скрипт переходит к командам пользователя (Armed или сразу Running).
    let (phase_commands, phase_status, pending) = match req.restart {
        Some(spec) => {
            let total = req
                .commands
                .iter()
                .map(|c| c.t + c.duration)
                .max()
                .unwrap_or(0);
            let pending = PendingScript {
                commands: req.commands,
                total_frames: total,
                status: if req.trigger.is_some() {
                    ScriptStatus::Armed
                } else {
                    ScriptStatus::Running
                },
            };
            (
                restart_commands(spec),
                ScriptStatus::Restarting,
                Some(pending),
            )
        }
        None => (
            req.commands,
            if req.trigger.is_some() {
                ScriptStatus::Armed
            } else {
                ScriptStatus::Running
            },
            None,
        ),
    };
    let total_frames = phase_commands
        .iter()
        .map(|c| c.t + c.duration)
        .max()
        .unwrap_or(0);
    // Сброс остатков keybind-эмуляции (ripper/blade) до старта.
    hooks::clear_keybind_emulation();
    let (trigger, trigger_ticks) = match req.trigger {
        Some(t) => (
            t.pos.map(|p| segment::Vec3 {
                x: p[0],
                y: p[1],
                z: p[2],
            }),
            t.ticks,
        ),
        None => (None, None),
    };
    let status = phase_status;
    let next_status = pending.as_ref().map(|p| p.status);
    clear_script_queue();
    guard.script = Some(ScriptState {
        id,
        name: req.name.clone(),
        text,
        fired_at: ScriptState::new_fired(&phase_commands),
        commands: phase_commands,
        frame: 0,
        status,
        total_frames,
        trigger,
        trigger_ticks,
        armed_ticks: 0,
        pending,
        player_was_found: false,
    });
    if phase_status == ScriptStatus::Restarting {
        logger::log_line(&format!(
            "api: script {} '{}' restart phase ({} frames), затем {:?}",
            id, req.name, total_frames, next_status
        ));
    } else if let Some(t) = trigger {
        logger::log_line(&format!(
            "api: script {} '{}' armed, waiting for trigger ({:.1},{:.1},{:.1})",
            id, req.name, t.x, t.y, t.z
        ));
    } else {
        logger::log_line(&format!(
            "api: script {} '{}' started ({} frames)",
            id, req.name, total_frames
        ));
    }
    (
        200,
        Response::ScriptRun(ScriptRunResponse {
            script_id: id,
            name: req.name,
            total_frames,
            status,
        }),
    )
}

/// `POST /script/stop` — остановка активного скрипта.
fn handle_script_stop(state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let mut guard = state.lock().unwrap();
    match guard.script.as_mut() {
        Some(s) if s.status.is_active() => {
            let id = s.id;
            stop_script(s);
            logger::log_line(&format!("api: script {} stopped by request", id));
            (
                200,
                Response::ScriptStop(ScriptStopResponse {
                    stopped: true,
                    script_id: id,
                }),
            )
        }
        _ => (
            404,
            Response::Error(ErrorResponse {
                error: "no active script".into(),
            }),
        ),
    }
}

/// `POST /eject` — запрос выгрузки DLL. Только ставит флаг: сам eject
/// (`shutdown()` + `drmod_hudhook::eject()`) выполняет render-цикл, когда увидит
/// флаг в следующем кадре. Из HTTP-потока это невозможно — `shutdown()`
/// джойнит сам себя, а `drmod_hudhook::eject()` обрабатывается в render-цикле.
/// Идемпотентно: повторный запрос до обработки флага тоже возвращает 200.
fn handle_eject(state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let mut guard = state.lock().unwrap();
    guard.eject_requested = true;
    logger::log_line("api: eject requested via POST /eject");
    (200, Response::Eject(EjectResponse { ejecting: true }))
}

/// `POST /phase` — смена фазы/подфазы (сцены). Тело: `{"name": "P370_RESTART"}`
/// (имя → хэш движка) или `{"id": 880}` (числовой id фазы, как `mission_id`);
/// опционально `arg2` (по умолчанию 0), `arg3` (-1), `mode` (0 или 1 —
/// вариант движковой функции `0x8E3040`/`0x8E30B0`). Только кладёт запрос:
/// сам `changePhase` вызывает render-цикл (движок не потокобезопасен),
/// см. [`game::change_phase`].
fn handle_phase(body: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    #[derive(Deserialize)]
    struct PhaseRequestJson {
        name: Option<String>,
        id: Option<u32>,
        arg2: Option<i32>,
        arg3: Option<i32>,
        mode: Option<u32>,
    }
    let req: PhaseRequestJson = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!("invalid body: {e}"),
                }),
            );
        }
    };
    let base_addr = state.lock().unwrap().base_addr;
    let id = match (req.id, req.name.as_deref()) {
        (Some(id), _) => id,
        (None, Some(name)) if !name.is_empty() && name.len() <= 31 => {
            match game::hash_name(base_addr, name) {
                Some(v) => v,
                None => {
                    return (
                        400,
                        Response::Error(ErrorResponse {
                            error: "bad name".into(),
                        }),
                    );
                }
            }
        }
        _ => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: "need name (1..=31 chars) or id".into(),
                }),
            );
        }
    };
    let pr = PhaseRequest {
        id,
        arg2: req.arg2.unwrap_or(0),
        arg3: req.arg3.unwrap_or(-1),
        mode: req.mode.unwrap_or(0),
    };
    state.lock().unwrap().phase_request = Some(pr);
    logger::log_line(&format!(
        "api: phase change requested: id=0x{:X} arg2={} arg3={} mode={}",
        pr.id, pr.arg2, pr.arg3, pr.mode
    ));
    (
        200,
        Response::Phase(PhaseResponse {
            id: format!("0x{:X}", pr.id),
            arg2: pr.arg2,
            arg3: pr.arg3,
            mode: pr.mode,
            queued: true,
        }),
    )
}

/// `POST /order` — заказ смены подфазы штатной функцией движка
/// (`RVA 0x94E1F0`, тот же путь, что использует сценарий). Тело:
/// `{"name": "P370_EVENT"}`; опционально `arg` (по умолчанию 1 — как у
/// естественного перехода) и `clear_event` (снять `STA_EVENT` перед вызовом:
/// во время события движок запрос игнорирует).
fn handle_order(body: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    #[derive(Deserialize)]
    struct OrderRequestJson {
        name: String,
        arg: Option<u32>,
        clear_event: Option<bool>,
    }
    let req: OrderRequestJson = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: format!("invalid body: {e}"),
                }),
            );
        }
    };
    if req.name.is_empty() || req.name.len() > 31 {
        return (
            400,
            Response::Error(ErrorResponse {
                error: "name must be 1..=31 chars".into(),
            }),
        );
    }
    let order = OrderRequest {
        name: req.name,
        arg: req.arg.unwrap_or(1),
        clear_event: req.clear_event.unwrap_or(false),
    };
    logger::log_line(&format!(
        "api: order subphase {} arg={} clear_event={}",
        order.name, order.arg, order.clear_event
    ));
    let name = order.name.clone();
    let arg = order.arg;
    let clear_event = order.clear_event;
    state.lock().unwrap().order_request = Some(order);
    (
        200,
        Response::Order(OrderResponse {
            name,
            arg,
            clear_event,
            queued: true,
        }),
    )
}

/// `GET /script/{id}` — статус скрипта.
fn handle_script_get(path: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let id_str = &path["/script/".len()..];
    let id: u32 = match id_str.parse() {
        Ok(v) => v,
        Err(_) => {
            return (
                400,
                Response::Error(ErrorResponse {
                    error: "invalid script id".into(),
                }),
            );
        }
    };
    let guard = state.lock().unwrap();
    match guard.script.as_ref().filter(|s| s.id == id) {
        Some(s) => (
            200,
            Response::ScriptStatus(ScriptStatusJson {
                id: s.id,
                name: s.name.clone(),
                status: s.status,
                frame: s.frame,
                total_frames: s.total_frames,
            }),
        ),
        None => (
            404,
            Response::Error(ErrorResponse {
                error: format!("script {} not found", id),
            }),
        ),
    }
}

/// `GET /script/{id}.tas` — скрипт как `.tas`-текст.
///
/// `id` — номер скрипта, либо `last`/пусто для текущего (последнего) скрипта.
/// `409`, если скрипт не выражается текстом (`when_enemy`/`raw_key`/`dik_key`).
fn handle_script_get_tas(path: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let id_str = path["/script/".len()..].trim_end_matches(".tas");
    let guard = state.lock().unwrap();

    let found = if id_str.is_empty() || id_str == "last" {
        guard.script.as_ref()
    } else {
        match id_str.parse::<u32>() {
            Ok(id) => guard.script.as_ref().filter(|s| s.id == id),
            Err(_) => {
                return (
                    400,
                    Response::Error(ErrorResponse {
                        error: "invalid script id".into(),
                    }),
                );
            }
        }
    };

    match found {
        Some(s) => match &s.text {
            Some(text) => (200, Response::Text(text.clone())),
            None => (
                409,
                Response::Error(ErrorResponse {
                    error: "script has no .tas form (when_enemy/raw_key/dik_key needs JSON)".into(),
                }),
            ),
        },
        None => (
            404,
            Response::Error(ErrorResponse {
                error: format!("script {} not found", id_str),
            }),
        ),
    }
}

/// `GET /logs` — кадры из кольцевого буфера по интервалу/скрипту.
fn handle_logs(query: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let params = parse_query(query);
    let guard = state.lock().unwrap();
    let now = guard.start.elapsed().as_millis() as u64;
    let from_ms = params
        .get("from_ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let to_ms = params
        .get("to_ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(now);
    let script_id = params.get("script_id").and_then(|v| v.parse().ok());
    let limit = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000)
        .min(MAX_LOG_LIMIT);
    let frames: Vec<LogFrameJson> = guard
        .ring
        .query(from_ms, to_ms, script_id, limit)
        .iter()
        .map(|f| f.to_json())
        .collect();
    (
        200,
        Response::Logs(LogsResponse {
            from_ms,
            to_ms,
            count: frames.len(),
            frames,
        }),
    )
}

/// `GET /logs.tas` — те же кадры кольца, но как `.tas`-скрипт: воспроизвести
/// прогон и тюнить его текстом. `human=1` оставляет только кадры без активного
/// скрипта (реальный ввод игрока, а не override).
///
/// Кадры перенумеровываются от нуля: `t` скрипта — тик симуляции, а `frame` кольца —
/// счётчик render-кадров, и разрыв между ними не должен становиться разрывом `t`.
/// Общие D-pad-биты разводятся по `menu_status_raw` кадра (`drmod-script::record`).
fn handle_logs_tas(query: &str, state: &Arc<Mutex<SharedState>>) -> (u16, Response) {
    let params = parse_query(query);
    let guard = state.lock().unwrap();
    let now = guard.start.elapsed().as_millis() as u64;
    let from_ms = params
        .get("from_ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let to_ms = params
        .get("to_ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(now);
    let script_id = params.get("script_id").and_then(|v| v.parse().ok());
    // Обрезать буфер по умолчанию нечем: выгрузка — про весь прогон, а `/logs` отдаёт *первые*
    // `limit` кадров окна, поэтому дефолт 1000 вернул бы только начало кольца.
    let limit = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(MAX_LOG_LIMIT)
        .min(MAX_LOG_LIMIT);
    let human = params.get("human").is_some_and(|v| v == "1" || v == "true");

    let frames = guard.ring.query(from_ms, to_ms, script_id, limit);
    let records: Vec<drmod_script::record::RecordFrame> = frames
        .iter()
        .filter(|f| !human || f.script_id.is_none())
        .enumerate()
        .map(|(index, frame)| drmod_script::record::RecordFrame {
            frame_index: index as u32,
            input: frame.input,
            ripper: frame.ripper_pressed,
            keybind_down: frame.keybind_down_bits,
            keybind_pressed: frame.keybind_pressed_bits,
            pos: frame.pos,
            menu_status_raw: frame.menu_status_raw,
        })
        .collect();

    match drmod_script::record::to_text(&records) {
        Ok(text) => (200, Response::Text(text)),
        Err(refused) => (
            400,
            Response::Error(ErrorResponse {
                error: refused.message().to_owned(),
            }),
        ),
    }
}

/// Пишет HTTP-ответ с телом и Connection: close (без keep-alive —
/// соединение живёт ровно один запрос, висящих соединений нет).
///
/// Тело — JSON для всех ответов, кроме [`Response::Text`]: `.tas`-текст отдаётся
/// как `text/plain`, без сериализации.
fn respond(stream: &mut TcpStream, code: u16, value: &Response) {
    let (content_type, body) = match value {
        Response::Text(text) => ("text/plain; charset=utf-8", text.clone()),
        _ => (
            "application/json; charset=utf-8",
            serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string()),
        ),
    };
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        code,
        reason,
        content_type,
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

/// Разбор query-строки в map (без URL-декодирования — параметры числовые).
fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

/// Парсинг скрипта из JSON-тела + пост-валидация лимитов. Serde покрывает
/// типы и неизвестные ключи (с path к полю), здесь — кросс-полевые проверки.
fn parse_script(body: &str) -> Result<ScriptRequest, String> {
    let req: ScriptRequest =
        serde_json::from_str(body).map_err(|e| format!("invalid script: {}", e))?;
    if req.name.len() > 64 {
        return Err("name too long (max 64)".into());
    }
    if req.commands.is_empty() {
        return Err("commands is empty".into());
    }
    for (i, cmd) in req.commands.iter().enumerate() {
        if cmd.duration == 0 {
            return Err(format!("commands[{}]: duration must be >= 1", i));
        }
        if cmd.t > MAX_SCRIPT_FRAMES || cmd.duration > MAX_SCRIPT_FRAMES {
            return Err(format!(
                "commands[{}]: t/duration exceeds max {}",
                i, MAX_SCRIPT_FRAMES
            ));
        }
        if cmd.t + cmd.duration > MAX_SCRIPT_FRAMES {
            return Err(format!(
                "commands[{}]: t+duration exceeds max {}",
                i, MAX_SCRIPT_FRAMES
            ));
        }
        if cmd.input.is_empty() {
            return Err(format!("commands[{}]: input is empty", i));
        }
    }
    Ok(req)
}

/// Вычисляет InputUnit кадра `script.frame` из активных команд и продвигает
/// скрипт. Keybind-действия подаются через эмуляцию `isKeybindPressed`
/// (фронт, 1 кадр) / `isKeybindDown` (удержание на время команды); меню-клавиши
/// (стрелки/Enter) — записью в кэш `ms_KeyInput` (меню читает их через
/// `isKeyDown`/`isKeyPressed`, а не через keybind'ы).
fn script_tick(
    script: &mut ScriptState,
    base_addr: usize,
    enemy: &crate::tas::types::EnemyState,
    player_pos: [f32; 3],
    player_vel_y: f32,
) -> InputOverride {
    let k = script.frame;
    // Режим `seed`: состояние LCG пишем **ровно на первом тике скрипта** — это
    // детерминированная точка движка. Запись из HTTP-потока (или по поллингу
    // /logs) слишком дрожит: число бросков до решения ИИ успевает разойтись,
    // и одинаковый сид даёт разный итог.
    if k == 0
        && (RNG_PIN.load(Ordering::Relaxed) == 4 || RNG_PIN.load(Ordering::Relaxed) == 5)
        && base_addr != 0
    {
        let addr = base_addr + RNG_STATE;
        let seed = RNG_SEED.load(Ordering::Relaxed);
        // SAFETY: адрес состояния LCG в памяти игры.
        unsafe { *(addr as *mut u32) = seed };
        if RNG_PIN.load(Ordering::Relaxed) == 5 {
            RNG_FREEZE.store(seed, Ordering::Relaxed);
            logger::log_line(&format!(
                "api: rng freeze 0x{seed:08X} на первом тике скрипта"
            ));
        } else {
            logger::log_line(&format!(
                "api: rng seed 0x{seed:08X} на первом тике скрипта"
            ));
        }
    }
    // Условные команды (`when_enemy`): спят, пока не выполнено условие по врагу.
    // При срабатывании подменяем `t` на текущий кадр — дальше работает обычная
    // логика (активное окно, фронт `pressed` на первом кадре).
    for idx in 0..script.commands.len() {
        if script.commands[idx].when_enemy.is_some() {
            let cond_ok = script.commands[idx]
                .when_enemy
                .as_ref()
                .is_some_and(|c| enemy_condition_ok(c, enemy, player_pos, player_vel_y));
            // Срабатывает один раз; с `repeat` — заново каждые `duration` кадров,
            // пока условие держится (несколько ударов в окне прыжка врага).
            let can_fire = match script.fired_at[idx] {
                None => true,
                Some(at) => {
                    script.commands[idx]
                        .when_enemy
                        .as_ref()
                        .is_some_and(|c| c.repeat)
                        && k >= at + script.commands[idx].duration
                }
            };
            if can_fire && cond_ok {
                script.commands[idx].t = k;
                script.fired_at[idx] = Some(k);
                logger::log_line(&format!(
                    "api: script '{}' команда {} сработала по врагу: anim={} frame={} \
                     дистанция={:.2} клинок_выше_игрока={:.2} игрок_y={:.2} (кадр {})",
                    script.name,
                    idx,
                    enemy.r_anim,
                    enemy.frame,
                    ((enemy.pos[0] - player_pos[0]).powi(2)
                        + (enemy.pos[1] - player_pos[1]).powi(2)
                        + (enemy.pos[2] - player_pos[2]).powi(2))
                    .sqrt(),
                    enemy.blade_y - player_pos[1],
                    player_pos[1],
                    k
                ));
            }
        }
    }
    let mut unit = InputUnit {
        valid_input: 1,
        ..Default::default()
    };
    let mut active = false;
    let mut ripper_edge = false;
    // Сырые клавиши меню: в паузе игра не гоняет тик ввода (InputUnit-override
    // до меню не доходит), клавиши меню читаются через isKeyDown/isKeyPressed
    // — эмулируем их коды (`raw_key`), детуры в hooks.rs вернут 1.
    let mut raw_down = [0u32; 6];
    let mut raw_pressed = [0u32; 6];
    // DIK-клавиша DirectInput подана на этом кадре (`dik_key`).
    let mut dik_active = false;
    let mut dik_mask = [0u32; 8];
    let mut blade_on = false;
    let mut ninja_on = false;
    let mut walk_on = false;
    let mut dodge_on = false;
    let mut lock_on = false;
    let mut subweapon = false;
    let mut item = false;
    let mut codec = false;
    let mut camera_reset = false;
    let mut zandatsu = false;
    // Бит направления, который был подан на ПРОШЛОМ кадре: фронт (`pressed`)
    // ставим только когда бит появляется заново — так же, как игра считает
    // `pressed` для реального ввода. Без фронта движения приёмы, которым нужен
    // «вперёд-вперёд-хэви» (`anim 110`), проигрываются без root motion.
    let mut dirs_prev = 0u32;
    {
        let pf = k.wrapping_sub(1);
        for cmd in &script.commands {
            if pf < cmd.t || pf >= cmd.t + cmd.duration {
                continue;
            }
            let i = &cmd.input;
            if i.forward {
                dirs_prev |= addresses::input_bits::FORWARD;
            }
            if i.backward {
                dirs_prev |= addresses::input_bits::BACK;
            }
            if i.left {
                dirs_prev |= addresses::input_bits::LEFT;
            }
            if i.right {
                dirs_prev |= addresses::input_bits::RIGHT;
            }
        }
    }
    for cmd in &script.commands {
        if k < cmd.t || k >= cmd.t + cmd.duration {
            continue;
        }
        let inp = &cmd.input;
        // Движение: биты направлений + left_stick (если не задан явно).
        let mut stick = [0.0f32, 0.0];
        if inp.forward {
            unit.buttons_down |= addresses::input_bits::FORWARD;
            if dirs_prev & addresses::input_bits::FORWARD == 0 {
                unit.buttons_pressed |= addresses::input_bits::FORWARD;
            }
            stick[1] -= 1000.0;
            active = true;
        }
        if inp.backward {
            unit.buttons_down |= addresses::input_bits::BACK;
            if dirs_prev & addresses::input_bits::BACK == 0 {
                unit.buttons_pressed |= addresses::input_bits::BACK;
            }
            stick[1] += 1000.0;
            active = true;
        }
        if inp.left {
            unit.buttons_down |= addresses::input_bits::LEFT;
            if dirs_prev & addresses::input_bits::LEFT == 0 {
                unit.buttons_pressed |= addresses::input_bits::LEFT;
            }
            stick[0] -= 1000.0;
            active = true;
        }
        if inp.right {
            unit.buttons_down |= addresses::input_bits::RIGHT;
            if dirs_prev & addresses::input_bits::RIGHT == 0 {
                unit.buttons_pressed |= addresses::input_bits::RIGHT;
            }
            stick[0] += 1000.0;
            active = true;
        }
        if stick != [0.0, 0.0] && inp.left_stick.is_none() {
            unit.left_stick = stick;
        }
        if inp.jump {
            unit.buttons_down |= addresses::input_bits::JUMP;
            if k == cmd.t {
                unit.buttons_pressed |= addresses::input_bits::JUMP;
            }
            active = true;
        }
        if inp.ar_mode {
            // AR-режим: бит 0x08 в InputUnit (как прыжок) — raw-подача через
            // кэш ms_KeyInput не работает (§10.3). Бит + фронт pressed.
            unit.buttons_down |= addresses::input_bits::AR_MODE;
            // if k == cmd.t {
            //     unit.buttons_pressed |= addresses::input_bits::AR_MODE;
            // }
            active = true;
        }
        if inp.weapon_select {
            // Меню выбора оружия: настоящий ввод — бит 0x01 (DPAD_LEFT).
            // Игра сама откроет меню, когда увидит бит. Зануляем бит, как
            // только меню открылось (GameMenuStatus == SelectWeaponMenu=9):
            // в меню бит 0x01 — навигация влево, листала бы слоты.
            // Так ввод воспроизводится как в записи (без прямой записи памяти).
            let in_weapon_menu = base_addr != 0
                // SAFETY: base_addr != 0 проверено в том же условии; 0x17E9F9C — MENU_STATUS в
                // статике модуля.
                && unsafe {
                    (base_addr as *const i32)
                        .add(0x17E9F9C / 4)
                        .read_unaligned()
                        == 9
                };
            if !in_weapon_menu {
                unit.buttons_down |= addresses::input_bits::WEAPON_SELECT;
                unit.buttons_pressed |= addresses::input_bits::WEAPON_SELECT;
            }
            active = true;
        }
        if inp.light_attack {
            unit.buttons_down |= addresses::input_bits::LIGHT_ATTACK;
            if k == cmd.t {
                unit.buttons_pressed |= addresses::input_bits::LIGHT_ATTACK;
            }
            active = true;
        }
        if inp.heavy_attack {
            unit.buttons_down |= addresses::input_bits::HEAVY_ATTACK;
            if k == cmd.t {
                unit.buttons_pressed |= addresses::input_bits::HEAVY_ATTACK;
            }
            active = true;
        }
        if let Some([dx, dy]) = inp.camera {
            unit.right_stick = [dx, dy];
            active = true;
        }
        // Hold-действия (isKeybindDown): удержание на все кадры команды.
        if inp.ninja_run {
            // Ниндзя-бег: для unit 0 игра читает бит 0x4000 в InputUnit
            // (реальный ввод LCtrl+W: cur_in down=00404000), а не
            // isKeybindDown(9) — call site 0x61DBE0 ставит биты 0x1000/0x8000
            // только для unit 1..3. Вход в состояние — по ФРОНТУ pressed=0x4000
            // (ручной бег: pressed=00004000 на 1-м кадре, r_anim=79); без
            // фронта игра не активирует ниндзя-бег (r_anim=71).
            unit.buttons_down |= addresses::input_bits::NINJA_RUN;
            if k == cmd.t {
                unit.buttons_pressed |= addresses::input_bits::NINJA_RUN;
            }
            ninja_on = true;
            active = true;
        }
        if inp.walk {
            walk_on = true;
            active = true;
        }
        if inp.dodge {
            dodge_on = true;
            active = true;
        }
        if inp.blade {
            // Блейд-режим: игра читает бит 0x800 в InputUnit (как ninja 0x4000) —
            // реальный ввод при удержании клавиши блейда даёт down=0x800 + фронт
            // pressed на 1-м кадре (запись 33 в БД). Keybind-эмуляция
            // (set_blade_hold) НЕ работает: игра вызывает isKeybindDown(8) только
            // в key-event обработке (0x61DA85), скрипт key events не создаёт.
            // Механизм — как в playback (replay.rs): подача InputUnit с битом 0x800.
            unit.buttons_down |= addresses::input_bits::BLADE;
            if k == cmd.t {
                unit.buttons_pressed |= addresses::input_bits::BLADE;
            }
            blade_on = true;
            active = true;
        }
        // Toggle-действия: удержание keybind'а на все кадры команды
        // (isKeybindDown; игра сама детектирует фронт). Клавиши 1/2/3 и Esc
        // игра читает как сырые клавиши — они обрабатываются ниже.
        if inp.ripper && k == cmd.t {
            // Ripper is a toggle with two input paths: the keybind 11 edge (the R key) and the
            // console L3+R3 combo, which the game reads straight from `InputUnit`
            // (`input_bits::ripper_stick_combo`, RVA 0x8106AD). Feed both: the stick bits are what
            // the gamepad does (and what the input dump shows), the keybind is the verified path
            // should the game read the unit differently. No double toggle: the combo is checked
            // before the keybind and jumps past it (enable — 0x8106BB, disable — 0x81053D).
            let sticks =
                addresses::input_bits::LEFT_STICK_CLICK | addresses::input_bits::RIGHT_STICK_CLICK;
            unit.buttons_down |= sticks;
            unit.buttons_pressed |= sticks;
            ripper_edge = true;
            active = true;
        }
        if inp.lock_on {
            lock_on = true;
            active = true;
        }
        if inp.subweapon {
            subweapon = true;
            active = true;
        }
        if inp.item {
            item = true;
            active = true;
        }
        if inp.codec {
            codec = true;
            active = true;
        }
        if inp.camera_reset {
            camera_reset = true;
            active = true;
        }
        if inp.zandatsu {
            zandatsu = true;
            active = true;
        }
        // Пауза (Esc) — бит 0x100 в InputUnit + фронт pressed: реальный Esc
        // кодируется именно им (debug.log 2026-09-10, P118_BEACH: кадр смены
        // статуса 1→3 PauseMenu имеет `cur_in down=00000100 pressed=00000100`).
        // Esc — это START геймпада, а не BUTTON_B (0x20).
        if inp.pause {
            unit.buttons_down |= addresses::input_bits::PAUSE;
            if k == cmd.t {
                unit.buttons_pressed |= addresses::input_bits::PAUSE;
            }
            active = true;
        }
        // Навигация в меню — D-Pad биты геймпада (0x1/0x2/0x4/0x8) + подтверждение
        // BUTTON_A (0x10). Проверено live (2026-08-19): подача битов в открытом
        // меню двигает выбор. Меню открывается отдельно — weapon_select через
        // прямую запись GameMenuStatus (см. выше).
        let menu_bits = [
            (inp.menu_up, addresses::input_bits::MENU_UP),
            (inp.menu_down, addresses::input_bits::MENU_DOWN),
            (inp.menu_left, addresses::input_bits::MENU_LEFT),
            (inp.menu_right, addresses::input_bits::MENU_RIGHT),
            (inp.confirm, addresses::input_bits::CONFIRM),
        ];
        for (on, bit) in menu_bits {
            if on {
                unit.buttons_down |= bit;
                if k == cmd.t {
                    unit.buttons_pressed |= bit;
                }
                active = true;
            }
        }
        if let Some(code) = inp.raw_key {
            set_key_bit(&mut raw_down, code);
            if k == cmd.t {
                set_key_bit(&mut raw_pressed, code);
            }
            active = true;
        }
        if let Some(dik) = inp.dik_key {
            set_dik_bit(&mut dik_mask, dik);
            dik_active = true;
            active = true;
        }
        if let Some(ls) = inp.left_stick {
            unit.left_stick = ls;
            active = true;
        }
    }
    // Ходьба: игра кодирует её магнитудой стика — Tab масштабирует стик ×0.5
    // (ручная ходьба: L=(0,-500), r_anim=2). Keybind 4 (walk) игра НЕ читает
    // через isKeybindDown (дизассемблирование 2026-08-18: call sites только
    // 1/2/3/9/20 + цикл 5..22) — эмуляция keybind'а не работает, персонаж
    // бежал (r_anim=3). Масштабируем итоговый стик (направления или явный).
    if walk_on {
        unit.left_stick = [unit.left_stick[0] * 0.5, unit.left_stick[1] * 0.5];
    }
    if ripper_edge {
        hooks::set_ripper_frames(1);
    }
    hooks::set_blade_hold(blade_on);
    hooks::set_keybind_hold(addresses::KEYBIND_NINJARUN, ninja_on);
    hooks::set_keybind_hold(addresses::KEYBIND_DEFFENSIVE_OFFENSIVE, dodge_on);
    hooks::set_keybind_hold(addresses::KEYBIND_SWITCH_LOCK_ON, lock_on);
    hooks::set_keybind_hold(addresses::KEYBIND_USE_SUBWEAPON, subweapon);
    hooks::set_keybind_hold(addresses::KEYBIND_USE_ITEM, item);
    hooks::set_keybind_hold(addresses::KEYBIND_CODEC_SCREEN, codec);
    hooks::set_keybind_hold(addresses::KEYBIND_CAMERA_RESET, camera_reset);
    hooks::set_keybind_hold(addresses::KEYBIND_EXECUTION, zandatsu);
    // Сырые клавиши меню живут один кадр: ставим биты текущего кадра, иначе
    // снимаем (меню не должно видеть «залипшую» стрелку).
    if raw_down.iter().any(|b| *b != 0) || raw_pressed.iter().any(|b| *b != 0) {
        hooks::set_raw_keys(raw_down, raw_pressed);
        // В меню детур `updateInputUnit` не выполняется (игра не гоняет тик
        // ввода), поэтому кэш `ms_KeyInput` обновляем сами — меню читает
        // именно его (реальные нажатия видны как `menu: press isKeyDown(...)`).
        hooks::apply_raw_keys();
    } else {
        hooks::clear_raw_keys();
    }
    if dik_active {
        hooks::set_dik_mask(dik_mask);
    } else {
        hooks::clear_dik_mask();
    }
    script.frame += 1;
    if script.frame >= script.total_frames && script.pending.is_none() {
        script.status = ScriptStatus::Done;
    }
    InputOverride {
        active,
        input: unit,
    }
}

/// Останавливает скрипт: снимает override, чистит очередь кадров и
/// keybind-эмуляцию.
fn stop_script(script: &mut ScriptState) {
    script.status = ScriptStatus::Stopped;
    replay::set_input_override(InputOverride::default());
    clear_script_queue();
    hooks::clear_keybind_emulation();
}

/// Углы камеры из pos→lookAt: yaw — поворот вокруг Y (atan2(dx, dz)),
/// pitch — наклон (atan2(dy, горизонталь)), roll — крен напрямую из m_fRoll.
/// Позволяет проверять camera/right_stick по логам: yaw меняется при повороте,
/// pitch — при наклоне (в отличие от позиции, где наклон даёт только малый y).
fn camera_angles(pos: [f32; 3], look_at: [f32; 3], roll: f32) -> [f32; 3] {
    let dx = look_at[0] - pos[0];
    let dy = look_at[1] - pos[1];
    let dz = look_at[2] - pos[2];
    let horiz = (dx * dx + dz * dz).sqrt();
    [dx.atan2(dz), dy.atan2(horiz), roll]
}

impl LogFrame {
    fn to_json(&self) -> LogFrameJson {
        LogFrameJson {
            t_ms: self.t_ms,
            frame: self.frame,
            script_id: self.script_id,
            menu_status: self.menu_status,
            menu_status_raw: self.menu_status_raw,
            script_phase: self.script_phase,
            enemy: self.enemy,
            fed_down_bits: self.fed_down_bits,
            fed_pressed_bits: self.fed_pressed_bits,
            fed_left_stick: self.fed_left_stick,
            keybind_down_bits: self.keybind_down_bits,
            keybind_pressed_bits: self.keybind_pressed_bits,
            pos: self.pos,
            rot: self.rot,
            vel: self.vel,
            hp: self.hp,
            r_anim: self.r_anim,
            ripper: self.ripper,
            ripper_pressed: self.ripper_pressed,
            blade: self.blade,
            camera_pos: self.camera_pos,
            camera_look_at: self.camera_look_at,
            camera_rot: camera_angles(self.camera_pos, self.camera_look_at, self.camera_roll),
            input: InputJson {
                buttons: decode_buttons(self.input.buttons_down),
                down_bits: self.input.buttons_down,
                pressed_bits: self.input.buttons_pressed,
                left_stick: self.input.left_stick,
                right_stick: self.input.right_stick,
            },
        }
    }
}

/// Ставит бит игрового кода клавиши в битмаску `m_aKeysDown`/`m_aKeysPressed`
/// (общая кодировка — `drmod_replay_types::key_codes`).
fn set_key_bit(bits: &mut [u32; 6], code: u32) {
    let index = drmod_replay_types::key_codes::index(code);
    if index < 6 {
        bits[index] |= drmod_replay_types::key_codes::bit(code);
    }
}

/// Ставит бит DIK-кода (0–255) в битмап из 8 слов: DIK — это линейный индекс
/// байта в `ms_InputKeys` (в отличие от игровых кодов клавиш — `key_codes`).
fn set_dik_bit(mask: &mut [u32; 8], dik: u32) {
    let index = (dik >> 5) as usize;
    if index < 8 {
        mask[index] |= 1 << (dik & 31);
    }
}

/// Декодирует битмаску `buttons_down` в имена действий (для логов).
fn decode_buttons(down: u32) -> Vec<&'static str> {
    let mut v = Vec::new();
    if down & addresses::input_bits::FORWARD != 0 {
        v.push("forward");
    }
    if down & addresses::input_bits::BACK != 0 {
        v.push("backward");
    }
    if down & addresses::input_bits::LEFT != 0 {
        v.push("left");
    }
    if down & addresses::input_bits::RIGHT != 0 {
        v.push("right");
    }
    if down & addresses::input_bits::JUMP != 0 {
        v.push("jump");
    }
    if down & addresses::input_bits::LIGHT_ATTACK != 0 {
        v.push("light_attack");
    }
    if down & addresses::input_bits::HEAVY_ATTACK != 0 {
        v.push("heavy_attack");
    }
    if down & addresses::input_bits::NINJA_RUN != 0 {
        v.push("ninja_run");
    }
    if down & addresses::input_bits::BLADE != 0 {
        v.push("blade");
    }
    // Stick clicks: on their own they code no script action, but paired they are the ripper's
    // second path (`ripper_stick_combo`), and without names the log cannot show it.
    if down & addresses::input_bits::LEFT_STICK_CLICK != 0 {
        v.push("l3");
    }
    if down & addresses::input_bits::RIGHT_STICK_CLICK != 0 {
        v.push("r3");
    }
    if down & addresses::input_bits::PAUSE != 0 {
        v.push("pause");
    }
    v
}

#[cfg(test)]
mod gunzip_tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn round_trips_a_script_body() {
        let body = br#"{"name":"probe","commands":[{"t":0,"duration":2,"input":{"jump":true}}]}"#;
        let inflated = gunzip_limited(&gzip(body), MAX_INFLATED_BYTES as usize).unwrap();
        assert_eq!(inflated, body);
    }

    #[test]
    fn refuses_data_that_is_not_gzip() {
        // Тело без gzip-заголовка: мод обязан ответить 400, а не паниковать.
        assert_eq!(
            gunzip_limited(b"not gzip at all", MAX_INFLATED_BYTES as usize),
            Err(InflateError::BadData)
        );
    }

    #[test]
    fn stops_a_zip_bomb_at_the_limit() {
        // 1 МиБ нулей сжимается в килобайты: без лимита распаковка съела бы
        // память 32-битного процесса. Проверяем, что обрыв происходит на лимите.
        let bomb = gzip(&vec![0u8; 1024 * 1024]);
        assert!(bomb.len() < 4096, "бомба должна быть маленькой на проводе");
        assert_eq!(
            gunzip_limited(&bomb, 64 * 1024),
            Err(InflateError::TooLarge)
        );
        // Тот же поток с достаточным лимитом распаковывается целиком.
        assert_eq!(
            gunzip_limited(&bomb, 2 * 1024 * 1024).unwrap().len(),
            1024 * 1024
        );
    }

    #[test]
    fn accepts_an_empty_body() {
        assert_eq!(gunzip_limited(&gzip(b""), 1024).unwrap(), Vec::<u8>::new());
    }
}

#[cfg(test)]
mod ring_tests {
    use super::*;

    /// Размер кадра буфера логов в памяти — цифра, на которую опираются
    /// `tools/script_size` (память буфера = `LOG_FRAME_BYTES` × `RING_CAPACITY`)
    /// и README тула. Поля `LogFrame` меняются, а цифру там забывают
    /// переизмерить, поэтому она пришпилена тестом: падение здесь означает,
    /// что `tools/script_size/README.md` и `measure.py::LOG_FRAME_BYTES`
    /// нужно пересчитать.
    #[test]
    fn log_frame_stays_232_bytes() {
        assert_eq!(std::mem::size_of::<LogFrame>(), 232);
    }
}

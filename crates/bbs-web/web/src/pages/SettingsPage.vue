<script setup lang="ts">
import { ref, computed, onMounted } from 'vue'
import { api, ApiError } from '../api/client'

interface ConfigData {
  config_file: string | null
  writable: boolean
  server_timezone: string
  bbs_name: string | null
  // True when bbs_name contains Unicode display-spoofing codepoints that
  // are stripped before the name is actually broadcast over the mesh — the
  // stored and broadcast values have diverged (supply-drop-bbs-wrh / #293).
  bbs_name_has_hidden_codepoints: boolean
  bbs_starting_room: string | null
  bbs_welcome_msg: string | null
  bbs_timezone: string | null
  location_latitude: number | null
  location_longitude: number | null
  location_share_in_advert: boolean | null
  backup_enabled: boolean | null
  backup_interval_hours: number | null
  backup_keep_daily: number | null
  backup_keep_weekly: number | null
  security_session_web_secs: number | null
  security_session_mesh_secs: number | null
  security_login_rate_per_min: number | null
  security_command_rate_per_min: number | null
  logging_level: string | null
}

interface AccessPolicyData {
  require_verify: boolean
  guest_room: string | null
  guest_room_id: number | null
}

interface RoomSummary {
  name: string
}

const form = ref({
  bbs_name: '',
  bbs_starting_room: '',
  bbs_welcome_msg: '',
  bbs_timezone: '',
  location_enabled: false,
  location_latitude: '',
  location_longitude: '',
  location_share_in_advert: true,
  backup_enabled: true,
  backup_interval_hours: 6,
  backup_keep_daily: 7,
  backup_keep_weekly: 4,
  security_session_web_hours: 12,
  security_session_mesh_days: 3,
  security_login_rate_per_min: 5,
  security_command_rate_per_min: 60,
  logging_level: 'INFO',
})

const configFile = ref<string | null>(null)
const writable = ref(false)
const bbsNameHasHiddenCodepoints = ref(false)
const loading = ref(false)
const saving = ref(false)

// Snapshot taken after each successful load/save; used for dirty detection.
const savedForm = ref<string>('')
const isDirty = computed(() => savedForm.value !== '' && JSON.stringify(form.value) !== savedForm.value)

const isFormValid = computed<boolean>(() => {
  const f = form.value
  if (!f.bbs_name.trim()) return false
  // Mirrors validate()'s byte-length check (see its comment for why) — kept
  // in sync manually since this is a separate reactive computed, not a call
  // into validate() itself (which has the side effect of populating
  // validationErrors on every evaluation, which would show errors before
  // the user has attempted to save).
  const nameBytes = new TextEncoder().encode(f.bbs_name).length
  const nameLimit = (f.location_enabled && f.location_share_in_advert) ? 23 : 31
  if (nameBytes > nameLimit) return false
  if (!f.bbs_starting_room.trim()) return false
  if (!f.bbs_timezone.trim()) return false
  if (timezones.value.length && !timezones.value.includes(f.bbs_timezone)) return false
  if (f.location_enabled) {
    const lat = parseFloat(f.location_latitude)
    const lon = parseFloat(f.location_longitude)
    if (isNaN(lat) || lat < -90 || lat > 90) return false
    if (isNaN(lon) || lon < -180 || lon > 180) return false
  }
  const { backup_interval_hours, backup_keep_daily, backup_keep_weekly,
          security_session_web_hours, security_session_mesh_days,
          security_login_rate_per_min, security_command_rate_per_min } = f
  if (!Number.isInteger(backup_interval_hours) || backup_interval_hours < 1 || backup_interval_hours > 168) return false
  if (!Number.isInteger(backup_keep_daily) || backup_keep_daily < 0 || backup_keep_daily > 365) return false
  if (!Number.isInteger(backup_keep_weekly) || backup_keep_weekly < 0 || backup_keep_weekly > 52) return false
  if (!Number.isInteger(security_session_web_hours) || security_session_web_hours < 1 || security_session_web_hours > 8760) return false
  if (!Number.isInteger(security_session_mesh_days) || security_session_mesh_days < 1 || security_session_mesh_days > 365) return false
  if (!Number.isInteger(security_login_rate_per_min) || security_login_rate_per_min < 1 || security_login_rate_per_min > 100) return false
  if (!Number.isInteger(security_command_rate_per_min) || security_command_rate_per_min < 1 || security_command_rate_per_min > 600) return false
  return true
})
const restarting = ref(false)
const restartOk = ref(false)
const loadError = ref<string | null>(null)
const saveOk = ref<string | null>(null)
const saveError = ref<string | null>(null)
const restartError = ref<string | null>(null)
const validationErrors = ref<Record<string, string>>({})

const rooms = ref<string[]>([])
const roomsLoading = ref(false)

const LOG_LEVELS = ['TRACE', 'DEBUG', 'INFO', 'WARN', 'ERROR']

const timezones = computed<string[]>(() => {
  try {
    return (Intl as any).supportedValuesOf('timeZone') as string[]
  } catch {
    return []
  }
})

function populateForm(c: ConfigData) {
  configFile.value = c.config_file
  writable.value = c.writable
  bbsNameHasHiddenCodepoints.value = c.bbs_name_has_hidden_codepoints

  form.value.bbs_name          = c.bbs_name          ?? 'Supply Drop BBS'
  form.value.bbs_starting_room = c.bbs_starting_room ?? 'Lobby'
  form.value.bbs_welcome_msg   = c.bbs_welcome_msg   ?? 'Welcome to {name}.'
  form.value.bbs_timezone      = c.bbs_timezone      ?? c.server_timezone ?? 'UTC'

  form.value.location_enabled   = c.location_latitude != null && c.location_longitude != null
  form.value.location_latitude  = c.location_latitude  != null ? String(c.location_latitude)  : ''
  form.value.location_longitude = c.location_longitude != null ? String(c.location_longitude) : ''
  form.value.location_share_in_advert = c.location_share_in_advert ?? true

  form.value.backup_enabled        = c.backup_enabled        ?? true
  form.value.backup_interval_hours = c.backup_interval_hours ?? 6
  form.value.backup_keep_daily     = c.backup_keep_daily     ?? 7
  form.value.backup_keep_weekly    = c.backup_keep_weekly    ?? 4

  form.value.security_session_web_hours    = Math.round((c.security_session_web_secs  ?? 43200)  / 3600)
  form.value.security_session_mesh_days    = Math.round((c.security_session_mesh_secs ?? 259200) / 86400)
  form.value.security_login_rate_per_min   = c.security_login_rate_per_min  ?? 5
  form.value.security_command_rate_per_min = c.security_command_rate_per_min ?? 60

  form.value.logging_level = c.logging_level ?? 'INFO'
}

async function load() {
  loading.value = true
  loadError.value = null
  try {
    const c = await api.get<ConfigData>('/api/v1/config')
    populateForm(c)
    savedForm.value = JSON.stringify(form.value)
  } catch (e: any) {
    if (e instanceof ApiError && e.status === 404) {
      loadError.value = 'Config file path not set. Add config_path to [plugins.web] in your config.toml.'
    } else {
      loadError.value = e?.message ?? 'failed to load config'
    }
  } finally {
    loading.value = false
  }
}

async function loadRooms() {
  roomsLoading.value = true
  try {
    const list = await api.get<RoomSummary[]>('/api/v1/rooms')
    rooms.value = list.map(r => r.name)
  } catch {
    // degrades gracefully to text input
  } finally {
    roomsLoading.value = false
  }
}

function validate(): boolean {
  const errs: Record<string, string> = {}

  // bbs.name doubles as the MeshCore advert node name, which the firmware
  // caps at 31 bytes — 23 if the advert also shares a GPS location, since
  // lat/lon costs 8 bytes of the same MAX_ADVERT_DATA_SIZE=32 budget (see
  // bbs_core::mesh_name on the Rust side). An over-length name silently
  // fails to advertise: every receiver clamps app_data before verifying the
  // signature, so it looks forged and just gets dropped, with no error
  // anywhere in the sending path.
  const sharingLocation = form.value.location_enabled && form.value.location_share_in_advert
  const nameLimit = sharingLocation ? 23 : 31
  if (!form.value.bbs_name.trim()) {
    errs.bbs_name = 'Name is required.'
  } else {
    // Count UTF-8 bytes, not characters — a flag emoji is 8 bytes.
    const bytes = new TextEncoder().encode(form.value.bbs_name).length
    if (bytes > nameLimit) {
      errs.bbs_name = sharingLocation
        ? `Name is ${bytes} bytes; maximum is 23 while sharing GPS location in adverts (31 otherwise — lat/lon costs 8 bytes of the same MeshCore advert-data limit).`
        : `Name is ${bytes} bytes; maximum is 31 (MeshCore advert limit; emoji count as several bytes each).`
    } else if ([...form.value.bbs_name].some((ch) => { const c = ch.codePointAt(0) ?? 0; return c < 0x20 || (c >= 0x7f && c <= 0x9f) })) {
      errs.bbs_name = 'Name must not contain control characters.'
    }
  }

  if (!form.value.bbs_starting_room.trim())
    errs.bbs_starting_room = 'Starting room is required.'

  if (!form.value.bbs_timezone.trim())
    errs.bbs_timezone = 'Timezone is required.'
  else if (timezones.value.length && !timezones.value.includes(form.value.bbs_timezone))
    errs.bbs_timezone = 'Not a valid IANA timezone name.'

  if (form.value.location_enabled) {
    const lat = parseFloat(form.value.location_latitude)
    const lon = parseFloat(form.value.location_longitude)
    if (isNaN(lat) || lat < -90 || lat > 90)
      errs.location_latitude = 'Must be a number between -90 and 90.'
    if (isNaN(lon) || lon < -180 || lon > 180)
      errs.location_longitude = 'Must be a number between -180 and 180.'
  }

  const { backup_interval_hours, backup_keep_daily, backup_keep_weekly,
          security_session_web_hours, security_session_mesh_days,
          security_login_rate_per_min, security_command_rate_per_min } = form.value

  if (!Number.isInteger(backup_interval_hours) || backup_interval_hours < 1 || backup_interval_hours > 168)
    errs.backup_interval_hours = 'Must be 1–168.'
  if (!Number.isInteger(backup_keep_daily) || backup_keep_daily < 0 || backup_keep_daily > 365)
    errs.backup_keep_daily = 'Must be 0–365.'
  if (!Number.isInteger(backup_keep_weekly) || backup_keep_weekly < 0 || backup_keep_weekly > 52)
    errs.backup_keep_weekly = 'Must be 0–52.'
  if (!Number.isInteger(security_session_web_hours) || security_session_web_hours < 1 || security_session_web_hours > 8760)
    errs.security_session_web_hours = 'Must be 1–8760.'
  if (!Number.isInteger(security_session_mesh_days) || security_session_mesh_days < 1 || security_session_mesh_days > 365)
    errs.security_session_mesh_days = 'Must be 1–365.'
  if (!Number.isInteger(security_login_rate_per_min) || security_login_rate_per_min < 1 || security_login_rate_per_min > 100)
    errs.security_login_rate_per_min = 'Must be 1–100.'
  if (!Number.isInteger(security_command_rate_per_min) || security_command_rate_per_min < 1 || security_command_rate_per_min > 600)
    errs.security_command_rate_per_min = 'Must be 1–600.'

  validationErrors.value = errs
  return Object.keys(errs).length === 0
}

async function save() {
  saveOk.value = null
  saveError.value = null
  if (!validate()) return

  saving.value = true
  try {
    const patch: Record<string, unknown> = {
      bbs_name:            form.value.bbs_name,
      bbs_starting_room:   form.value.bbs_starting_room,
      bbs_welcome_msg:     form.value.bbs_welcome_msg,
      bbs_timezone:        form.value.bbs_timezone,
      backup_enabled:                form.value.backup_enabled,
      backup_interval_hours:         form.value.backup_interval_hours,
      backup_keep_daily:             form.value.backup_keep_daily,
      backup_keep_weekly:            form.value.backup_keep_weekly,
      security_session_web_secs:     form.value.security_session_web_hours * 3600,
      security_session_mesh_secs:    form.value.security_session_mesh_days * 86400,
      security_login_rate_per_min:   form.value.security_login_rate_per_min,
      security_command_rate_per_min: form.value.security_command_rate_per_min,
      logging_level: form.value.logging_level,
    }

    if (form.value.location_enabled) {
      patch.location_latitude  = parseFloat(form.value.location_latitude)
      patch.location_longitude = parseFloat(form.value.location_longitude)
    } else {
      patch.location_latitude  = null
      patch.location_longitude = null
    }
    patch.location_share_in_advert = form.value.location_share_in_advert

    const res = await api.patch<{ message: string }>('/api/v1/config', patch)
    saveOk.value = res.message
    savedForm.value = JSON.stringify(form.value)
  } catch (e: any) {
    saveError.value = e?.message ?? 'failed to save config'
  } finally {
    saving.value = false
  }
}

async function restartService() {
  restarting.value = true
  restartOk.value = false
  restartError.value = null
  try {
    await api.post('/api/v1/restart')
  } catch (e: any) {
    // A network error here means the process died before responding —
    // that's fine, the restart happened. Any other error is a real failure.
    if (!(e instanceof TypeError)) {
      restarting.value = false
      restartError.value = e?.message ?? 'restart request failed'
      return
    }
  }
  // Poll /api/v1/health until the server comes back (up to 60 s).
  for (let i = 0; i < 30; i++) {
    await new Promise(r => setTimeout(r, 2000))
    try {
      const r = await fetch('/api/v1/health')
      if (r.ok) {
        restartOk.value = true
        restarting.value = false
        setTimeout(() => window.location.reload(), 1500)
        return
      }
    } catch {
      // still coming back up — keep polling
    }
  }
  restarting.value = false
  restartError.value = 'Service did not come back within 60 s. Check: journalctl -u supply-drop-bbs -f'
}

// ── Access policy ─────────────────────────────────────────────────────────────

const accessPolicy = ref<AccessPolicyData | null>(null)
const accessPolicyLoading = ref(false)
const accessPolicyError = ref<string | null>(null)

// Working copy, updated independently of the main config form.
const apRequireVerify = ref(true)
const apGuestRoom = ref('')
const apGuestRoomEnabled = ref(false)

const accessPolicySaving = ref(false)
const accessPolicySaveOk = ref<string | null>(null)
const accessPolicySaveError = ref<string | null>(null)

// Saving with the checkbox on and an empty name sends `guest_room: null` to
// the API (the "disable" signal) — the box then visibly un-checks itself on
// the next load with no explanation of why. Block save instead of letting
// that happen silently.
const guestRoomNameMissing = computed(
  () => apGuestRoomEnabled.value && apGuestRoom.value.trim() === ''
)

const GUEST_ROOM_ERROR = 'Enter a guest room name, or uncheck "Allow unverified users to access a guest room" above.'

// A server-side `guest_room: ""` (empty, non-null — reachable via a
// hand-edited config.toml or a raw PATCH) must NOT be treated as "enabled
// with a name": that would trip guestRoomNameMissing immediately on load,
// blocking Save before the sysop has touched anything.
function applyAccessPolicy(p: AccessPolicyData) {
  apRequireVerify.value    = p.require_verify
  apGuestRoomEnabled.value = !!p.guest_room?.trim()
  apGuestRoom.value        = p.guest_room ?? ''
}

async function loadAccessPolicy() {
  accessPolicyLoading.value = true
  accessPolicyError.value = null
  try {
    const p = await api.get<AccessPolicyData>('/api/v1/access-policy')
    accessPolicy.value = p
    applyAccessPolicy(p)
  } catch (e: any) {
    accessPolicyError.value = e?.message ?? 'failed to load access policy'
  } finally {
    accessPolicyLoading.value = false
  }
}

async function saveAccessPolicy() {
  if (guestRoomNameMissing.value) {
    accessPolicySaveOk.value = null
    accessPolicySaveError.value = GUEST_ROOM_ERROR
    return
  }
  accessPolicySaving.value   = true
  accessPolicySaveOk.value   = null
  accessPolicySaveError.value = null
  try {
    const patch: Record<string, unknown> = {
      require_verify: apRequireVerify.value,
      guest_room: apGuestRoomEnabled.value
        ? (apGuestRoom.value.trim() || null)
        : null,
    }
    const updated = await api.patch<AccessPolicyData>('/api/v1/access-policy', patch)
    accessPolicy.value       = updated
    applyAccessPolicy(updated)
    accessPolicySaveOk.value = 'Access policy updated. Changes take effect immediately.'
  } catch (e: any) {
    accessPolicySaveError.value = e?.message ?? 'failed to save access policy'
  } finally {
    accessPolicySaving.value = false
  }
}

interface RadioPresetDetail {
  name: string
  frequency_hz: number
  bandwidth_hz: number
  spreading_factor: number
  coding_rate: number
  tx_power_dbm: number
}

interface RadioConfigData {
  preset: string | null
  frequency_hz: number | null
  bandwidth_hz: number | null
  spreading_factor: number | null
  coding_rate: number | null
  tx_power_dbm: number | null
  connection_type: string | null
  serial_port: string | null
  path_bytes: number | null
  advert_scope: string | null
  presets: RadioPresetDetail[]
}

const radioConfig = ref<RadioConfigData | null>(null)
const radioPresets = ref<RadioPresetDetail[]>([])
const radioLoading = ref(false)
const radioError = ref<string | null>(null)
const radioSaving = ref(false)
const radioSaveOk = ref<string | null>(null)
const radioSaveError = ref<string | null>(null)

// Working copy: always show all fields, preset just fills them in.
// Typed string | number, not string: Vue's v-model casts to a number for any
// <input type="number">, with or without the .number modifier, so these hold
// a real number once the operator types into them and only start out as ''.
const radioPreset = ref<string>('')  // '' means no preset selected
const radioFrequencyHz = ref<string | number>('')
const radioBandwidthHz = ref<string | number>('')
const radioSpreadingFactor = ref<string | number>('')
const radioCodingRate = ref<string | number>('')
const radioTxPowerDbm = ref<string | number>('')
// Routing path-hash width (companion-protocol setting, not a physical radio
// param; applies to every connection type). Always 2 or 3; default 3.
const radioPathBytes = ref<number>(3)
// MeshCore region the BBS's adverts are scoped to; blank means not set (the BBS
// leaves the radio's own scope alone).
const radioAdvertScope = ref<string>('')

// A blank <input type="number"> stays the empty string (never NaN or 0) per
// Vue's numeric cast, so this correctly distinguishes "not entered" from a
// legitimately-zero value like 0 dBm TX power. Don't use a truthy check
// (`!x.value`) for this - 0 is falsy too.
function isBlank(v: string | number): boolean {
  return v === ''
}

function applyPreset(name: string): boolean {
  const p = radioPresets.value.find(p => p.name === name)
  if (!p) return false
  radioFrequencyHz.value     = String(p.frequency_hz)
  radioBandwidthHz.value     = String(p.bandwidth_hz)
  radioSpreadingFactor.value = String(p.spreading_factor)
  radioCodingRate.value      = String(p.coding_rate)
  radioTxPowerDbm.value      = String(p.tx_power_dbm)
  return true
}

// Fired only by the operator picking a preset from the dropdown, not a
// watch() on radioPreset. loadRadioConfig() also sets radioPreset.value to
// reflect a stored preset name; a watch() would fire from that too and
// clobber individually-overridden fields loaded moments earlier with the
// preset's raw defaults every time the page loads.
function onRadioPresetChange() {
  if (radioPreset.value) applyPreset(radioPreset.value)
}

async function loadRadioConfig() {
  radioLoading.value = true
  radioError.value = null
  try {
    const r = await api.get<RadioConfigData>('/api/v1/radio-config')
    radioConfig.value = r
    radioPresets.value = r.presets
    radioPreset.value = r.preset ?? ''
    radioPathBytes.value = r.path_bytes ?? 3
    radioAdvertScope.value = r.advert_scope ?? ''
    // Prefer stored individual values; if none, fall back to preset values
    if (r.frequency_hz != null || r.bandwidth_hz != null || r.spreading_factor != null ||
        r.coding_rate != null || r.tx_power_dbm != null) {
      radioFrequencyHz.value     = r.frequency_hz     != null ? String(r.frequency_hz)     : ''
      radioBandwidthHz.value     = r.bandwidth_hz     != null ? String(r.bandwidth_hz)     : ''
      radioSpreadingFactor.value = r.spreading_factor != null ? String(r.spreading_factor) : ''
      radioCodingRate.value      = r.coding_rate      != null ? String(r.coding_rate)      : ''
      radioTxPowerDbm.value      = r.tx_power_dbm     != null ? String(r.tx_power_dbm)     : ''
    } else if (r.preset && !applyPreset(r.preset)) {
      radioError.value = `Saved preset "${r.preset}" is not in the current preset list. Pick a preset or enter values manually.`
    }
  } catch (e: any) {
    radioError.value = e?.message ?? 'failed to load radio config'
  } finally {
    radioLoading.value = false
  }
}

async function saveRadioConfig() {
  radioSaving.value    = true
  radioSaveOk.value    = null
  radioSaveError.value = null
  try {
    const patch: Record<string, unknown> = {
      preset:           radioPreset.value || null,
      frequency_hz:     !isBlank(radioFrequencyHz.value)     ? parseInt(String(radioFrequencyHz.value), 10)     : null,
      bandwidth_hz:     !isBlank(radioBandwidthHz.value)     ? parseInt(String(radioBandwidthHz.value), 10)     : null,
      spreading_factor: !isBlank(radioSpreadingFactor.value) ? parseInt(String(radioSpreadingFactor.value), 10) : null,
      coding_rate:      !isBlank(radioCodingRate.value)      ? parseInt(String(radioCodingRate.value), 10)      : null,
      tx_power_dbm:     !isBlank(radioTxPowerDbm.value)      ? parseInt(String(radioTxPowerDbm.value), 10)      : null,
      path_bytes:       radioPathBytes.value,
      advert_scope:     radioAdvertScope.value.trim() || null,
    }
    const updated = await api.patch<RadioConfigData>('/api/v1/radio-config', patch)
    radioConfig.value = updated
    // Show the stored form (a leading # is dropped when saving).
    radioAdvertScope.value = updated.advert_scope ?? ''
    radioSaveOk.value = 'Radio config saved to config.toml.'
  } catch (e: any) {
    radioSaveError.value = e?.message ?? 'failed to save radio config'
  } finally {
    radioSaving.value = false
  }
}

const radioApplying = ref(false)
const radioApplyOk = ref<string | null>(null)
const radioApplyError = ref<string | null>(null)

async function applyRadioConfig() {
  radioApplying.value  = true
  radioApplyOk.value   = null
  radioApplyError.value = null
  if (isBlank(radioFrequencyHz.value) || isBlank(radioBandwidthHz.value) ||
      isBlank(radioSpreadingFactor.value) || isBlank(radioCodingRate.value) ||
      isBlank(radioTxPowerDbm.value)) {
    radioApplyError.value = 'All five fields must be set before applying to the device.'
    radioApplying.value = false
    return
  }
  try {
    await api.post('/api/v1/radio-config/apply', {
      frequency_hz:     parseInt(String(radioFrequencyHz.value), 10),
      bandwidth_hz:     parseInt(String(radioBandwidthHz.value), 10),
      spreading_factor: parseInt(String(radioSpreadingFactor.value), 10),
      coding_rate:      parseInt(String(radioCodingRate.value), 10),
      tx_power_dbm:     parseInt(String(radioTxPowerDbm.value), 10),
    })
    radioApplyOk.value = 'Radio parameters applied to device.'
  } catch (e: any) {
    radioApplyError.value = e?.message ?? 'failed to apply radio config'
  } finally {
    radioApplying.value = false
  }
}

// ── Meshtastic region / modem preset constants ────────────────────────────────

const MESHTASTIC_REGIONS = [
  { value: 0,  label: 'UNSET: not configured' },
  { value: 1,  label: 'US: United States (902–928 MHz)' },
  { value: 2,  label: 'EU_433: Europe 433 MHz' },
  { value: 3,  label: 'EU_868: Europe 868 MHz' },
  { value: 4,  label: 'CN: China 470–510 MHz' },
  { value: 5,  label: 'JP: Japan 920–923 MHz' },
  { value: 6,  label: 'ANZ: Australia/New Zealand 915–928 MHz' },
  { value: 7,  label: 'KR: South Korea 920–923 MHz' },
  { value: 8,  label: 'TW: Taiwan 920–925 MHz' },
  { value: 9,  label: 'RU: Russia 868 MHz' },
  { value: 10, label: 'IN: India 865–867 MHz' },
  { value: 11, label: 'NZ_865: New Zealand 865 MHz' },
  { value: 12, label: 'TH: Thailand 920–925 MHz' },
  { value: 13, label: 'LORA_24: 2.4 GHz (SX128x)' },
  { value: 14, label: 'UA_433: Ukraine 433 MHz' },
  { value: 15, label: 'UA_868: Ukraine 868 MHz (deprecated in firmware 2.8)' },
  { value: 16, label: 'MY_433: Malaysia 433 MHz' },
  { value: 17, label: 'MY_919: Malaysia 919 MHz' },
  { value: 18, label: 'SG_923: Singapore 923 MHz' },
  { value: 19, label: 'PH_433: Philippines 433MHz' },
  { value: 20, label: 'PH_868: Philippines 868MHz' },
  { value: 21, label: 'PH_915: Philippines 915MHz' },
  { value: 22, label: 'ANZ_433: Australia / New Zealand 433MHz' },
  { value: 23, label: 'KZ_433: Kazakhstan 433MHz' },
  { value: 24, label: 'KZ_863: Kazakhstan 863MHz' },
  { value: 25, label: 'NP_865: Nepal 865MHz' },
  { value: 26, label: 'BR_902: Brazil 902MHz' },
  { value: 27, label: 'ITU1_2M: ITU Region 1 / Amateur 2m' },
  { value: 28, label: 'ITU2_2M: ITU Region 2 / Amateur 2m' },
  { value: 29, label: 'EU_866: European Union 866MHz' },
  { value: 30, label: 'EU_874: European Union 874MHz' },
  { value: 31, label: 'EU_917: European Union 917MHz' },
  { value: 32, label: 'EU_N_868: European Union 868MHz (Narrow)' },
  { value: 33, label: 'ITU3_2M: ITU Region 3 / Amateur 2m' },
  { value: 34, label: 'ITU1_70CM: ITU Region 1 / Amateur 70cm' },
  { value: 35, label: 'ITU2_70CM: ITU Region 2 / Amateur 70cm' },
  { value: 36, label: 'ITU3_70CM: ITU Region 3 / Amateur 70cm' },
  { value: 37, label: 'ITU2_125CM: ITU Region 2 / Amateur 1.25m' },
]

const MESHTASTIC_PRESETS = [
  { value: 0, label: 'LONG_FAST: long range, fast (default)' },
  { value: 1, label: 'LONG_SLOW: long range, slow (deprecated)' },
  { value: 2, label: 'VERY_LONG_SLOW: very long range, slow (deprecated)' },
  { value: 3, label: 'MEDIUM_SLOW: medium range, slow' },
  { value: 4, label: 'MEDIUM_FAST: medium range, fast' },
  { value: 5, label: 'SHORT_SLOW: short range, slow' },
  { value: 6, label: 'SHORT_FAST: short range, fast' },
  { value: 7, label: 'LONG_MODERATE: long range, moderate (125 kHz)' },
  { value: 8, label: 'SHORT_TURBO: fastest (500 kHz, not legal everywhere)' },
  { value: 9, label: 'LONG_TURBO: long range, 500 kHz' },
  { value: 10, label: 'LITE_FAST: EU_866 compliant, ~MEDIUM_FAST range' },
  { value: 11, label: 'LITE_SLOW: EU_866 compliant, ~LONG_FAST range' },
  { value: 12, label: 'NARROW_FAST: EU_868 62.5 kHz, ~SHORT_SLOW range' },
  { value: 13, label: 'NARROW_SLOW: EU_868 62.5 kHz, ~LONG_FAST range' },
  { value: 14, label: 'TINY_FAST: tiny, fast' },
  { value: 15, label: 'TINY_SLOW: tiny, slow' },
  { value: 16, label: 'MEDIUM_TURBO: medium range, turbo' },
]

// Region frequency ranges (MHz) and preset bandwidths (kHz), used to show the
// frequency the device will operate on. Mirrors the Meshtastic firmware's
// region table and modem-preset bandwidths.
const MESHTASTIC_REGION_FREQ: Record<number, { start: number; end: number }> = {
  1:  { start: 902.0,  end: 928.0 },   // US
  2:  { start: 433.0,  end: 434.0 },   // EU_433
  3:  { start: 869.4,  end: 869.65 },  // EU_868
  4:  { start: 470.0,  end: 510.0 },   // CN
  5:  { start: 920.8,  end: 927.8 },   // JP
  6:  { start: 915.0,  end: 928.0 },   // ANZ
  7:  { start: 920.0,  end: 923.0 },   // KR
  8:  { start: 920.0,  end: 925.0 },   // TW
  9:  { start: 868.7,  end: 869.2 },   // RU
  10: { start: 865.0,  end: 867.0 },   // IN
  11: { start: 864.0,  end: 868.0 },   // NZ_865
  12: { start: 920.0,  end: 925.0 },   // TH
  13: { start: 2400.0, end: 2483.5 },  // LORA_24
  14: { start: 433.0,  end: 434.7 },   // UA_433
  15: { start: 868.0,  end: 868.6 },   // UA_868
  16: { start: 433.0,  end: 435.0 },   // MY_433
  17: { start: 919.0,  end: 924.0 },   // MY_919
  18: { start: 917.0,  end: 925.0 },   // SG_923
}
const MESHTASTIC_PRESET_BW_KHZ: Record<number, number> = {
  0: 250, 1: 125, 3: 250, 4: 250, 5: 250, 6: 250,
  7: 125, 8: 500, 9: 500, 10: 250, 11: 250, 12: 62.5, 13: 62.5,
}

// ── Meshtastic radio ──────────────────────────────────────────────────────────

const meshtasticRadioLoading = ref(false)
const meshtasticRadioSaving = ref(false)
const meshtasticRadioError = ref<string | null>(null)
const meshtasticRadioOk = ref<string | null>(null)

// The radio's modem mode and preset as last loaded from it. Display only:
// what a save does to the modem settings is the dropdown choice below.
const meshtasticUsePreset = ref(true)
const meshtasticModemPreset = ref(0)
const meshtasticBandwidth = ref(0)
const meshtasticSpreadFactor = ref(11)
const meshtasticCodingRate = ref(8)
const meshtasticFrequencyOffset = ref(0)
const meshtasticRegion = ref(0)
const meshtasticHopLimit = ref(3)
const meshtasticTxEnabled = ref(true)
const meshtasticTxPower = ref(17)
const meshtasticChannelNum = ref(0)
const meshtasticOverrideFrequency = ref(0)
const meshtasticRxBoostedGain = ref(true)
const meshtasticIgnoreMqtt = ref(true)
// True once the form holds the radio's real LoRa settings (from the snapshot,
// "refresh from device", or a post-save confirm). Saving waits for it, since
// the other fields are sent as shown (#418).
const meshtasticRadioLoaded = ref(false)

// UNSET stops the radio transmitting, so it is offered only as the disabled
// current value when the radio reports it. The server never writes it.
const meshtasticRegionOptions = computed(() =>
  MESHTASTIC_REGIONS.filter(r => r.value !== 0 || meshtasticRegion.value === 0),
)

// "Modem preset" dropdown value meaning "don't manage the modem settings":
// the BBS pins no preset and leaves the radio's own modem settings (preset or
// custom) alone. Real presets are 0 and up.
const MESHTASTIC_DONT_MANAGE = -1
// What a save does to the modem settings: MESHTASTIC_DONT_MANAGE, or the
// preset to put the radio on and keep it on. Set from config.toml's pinned
// preset by applyMeshtasticPin (page load and "refresh from device") and by
// the operator; applyMeshtasticRadioFields never changes it (wat8.7).
const meshtasticPresetChoice = ref<number>(MESHTASTIC_DONT_MANAGE)
// True once the pinned preset has been read from config.toml (both radio
// endpoints report it). Saving waits for it: otherwise a failed snapshot load
// leaves the dropdown on "don't manage" and a save would silently unpin.
const meshtasticPinKnown = ref(false)
function applyMeshtasticPin(r: any) {
  if (r && 'pinned_modem_preset' in r) {
    meshtasticPresetChoice.value =
      typeof r.pinned_modem_preset === 'number' ? r.pinned_modem_preset : MESHTASTIC_DONT_MANAGE
    meshtasticPinKnown.value = true
  }
}

// Meshtastic reports a custom bandwidth in whole kHz; 31 and 62 stand for
// 31.25 and 62.5 kHz.
function meshtasticCustomBwKhz(bw: number): number | null {
  const fractional: Record<number, number> = { 31: 31.25, 62: 62.5 }
  if (!bw) return null
  return fractional[bw] ?? bw
}

// Frequency (MHz) the device will use, derived from region + preset + channel
// slot. Channel slot is the configured channel_num (1-based; 0 = device auto-
// selects slot 1 by default, or a slot hashed from the channel name).
const meshtasticDerivedFreq = computed<number | null>(() => {
  const r = MESHTASTIC_REGION_FREQ[meshtasticRegion.value]
  if (!r) return null
  // With a preset chosen, that preset's bandwidth; otherwise the radio's own.
  // Unknown bandwidths show no frequency rather than a guess.
  let bw: number | null
  if (meshtasticPresetChoice.value !== MESHTASTIC_DONT_MANAGE) {
    bw = MESHTASTIC_PRESET_BW_KHZ[meshtasticPresetChoice.value] ?? null
  } else if (meshtasticUsePreset.value) {
    bw = MESHTASTIC_PRESET_BW_KHZ[meshtasticModemPreset.value] ?? null
  } else {
    bw = meshtasticCustomBwKhz(meshtasticBandwidth.value)
  }
  if (bw === null) return null
  const slot = meshtasticChannelNum.value > 0 ? meshtasticChannelNum.value - 1 : 0
  const freq = r.start + bw / 2000 + slot * (bw / 1000)
  return Math.round(freq * 1000) / 1000
})

// What the Frequency field shows/edits: the override when set, otherwise the
// region/preset-derived default. Entering the derived value (or 0/blank) clears
// the override so the device keeps deriving it from the region.
const meshtasticFreqInput = computed<number>({
  get() {
    if (meshtasticOverrideFrequency.value && meshtasticOverrideFrequency.value !== 0) {
      return meshtasticOverrideFrequency.value
    }
    return meshtasticDerivedFreq.value ?? 0
  },
  set(v) {
    if (!v || v === meshtasticDerivedFreq.value) {
      meshtasticOverrideFrequency.value = 0
    } else {
      meshtasticOverrideFrequency.value = v
    }
  },
})

// Called from three places (initial load, snapshot refresh, post-save device
// confirm) to write these refs programmatically. Do not add a watch() on any
// of them: a watch() can't tell a programmatic assignment here from the
// operator changing a dropdown, and the MeshCore radio-preset section hit
// exactly that bug (see onRadioPresetChange above) - a watch fired from this
// kind of load-time assignment and overwrote values that had just been set
// correctly. Wire any "reapply on selection change" behavior through an
// explicit @change handler instead.
function applyMeshtasticRadioFields(r: any) {
  meshtasticUsePreset.value         = r.use_preset ?? false
  meshtasticModemPreset.value       = r.modem_preset ?? 0
  meshtasticBandwidth.value         = r.bandwidth ?? 0
  meshtasticSpreadFactor.value      = r.spread_factor ?? 11
  meshtasticCodingRate.value        = r.coding_rate ?? 8
  meshtasticFrequencyOffset.value   = r.frequency_offset ?? 0
  meshtasticRegion.value            = r.region ?? 0
  meshtasticHopLimit.value          = r.hop_limit ?? 3
  meshtasticTxEnabled.value         = r.tx_enabled ?? true
  meshtasticTxPower.value           = r.tx_power ?? 17
  meshtasticChannelNum.value        = r.channel_num ?? 0
  meshtasticOverrideFrequency.value = r.override_frequency ?? 0
  meshtasticRxBoostedGain.value     = r.sx126x_rx_boosted_gain ?? true
  meshtasticIgnoreMqtt.value        = r.ignore_mqtt ?? true
  meshtasticRadioLoaded.value       = true
}

async function loadMeshtasticRadio(opts: { silent?: boolean } = {}) {
  meshtasticRadioLoading.value = true
  meshtasticRadioError.value = null
  meshtasticRadioOk.value = null
  try {
    const r = await api.get<any>('/api/v1/meshtastic-radio-config')
    applyMeshtasticRadioFields(r)
    applyMeshtasticPin(r)
    if (!opts.silent) meshtasticRadioOk.value = 'Loaded from device.'
  } catch (e: any) {
    // On the silent mount-time load, stay quiet when the transport isn't
    // connected — the user can hit "load from device" explicitly.
    if (!opts.silent) {
      meshtasticRadioError.value = e?.message ?? 'failed to load meshtastic radio config'
    }
  } finally {
    meshtasticRadioLoading.value = false
  }
}

async function saveMeshtasticRadio() {
  meshtasticRadioError.value = null
  meshtasticRadioOk.value = null
  // The server merges this onto the radio's current LoRa config, so the modem
  // fields are sent only when a preset is chosen. "Don't manage" sends none and
  // the radio keeps its own modem settings, preset or custom (wat8.2, wat8.7).
  const manage = meshtasticPresetChoice.value !== MESHTASTIC_DONT_MANAGE
  const modem = manage
    ? { manage_preset: true, use_preset: true, modem_preset: meshtasticPresetChoice.value }
    : { manage_preset: false }
  meshtasticRadioSaving.value = true
  try {
    const res = await api.patch<any>('/api/v1/meshtastic-radio-config', {
      ...modem,
      frequency_offset:   meshtasticFrequencyOffset.value,
      region:             meshtasticRegion.value,
      hop_limit:          meshtasticHopLimit.value,
      tx_enabled:         meshtasticTxEnabled.value,
      tx_power:           meshtasticTxPower.value,
      channel_num:        meshtasticChannelNum.value,
      override_frequency: meshtasticOverrideFrequency.value,
      sx126x_rx_boosted_gain: meshtasticRxBoostedGain.value,
      ignore_mqtt:        meshtasticIgnoreMqtt.value,
    })
    if (res?.applied === false) {
      meshtasticRadioOk.value = res?.message ?? 'Saved. The device is not connected right now; these settings will be applied when the BBS next connects to it.'
    } else if (res?.confirmed && res?.device_config) {
      // Update the form to reflect the device's actual current values.
      applyMeshtasticRadioFields(res.device_config)
      meshtasticRadioOk.value = 'Applied and confirmed on device.'
    } else {
      meshtasticRadioOk.value = res?.message ?? 'Settings sent. Use "refresh from device" shortly to confirm.'
    }
    // The device write can succeed while saving config.toml fails. The running
    // BBS keeps the new settings, but a restart would re-apply the old file and
    // undo them (#418), so say so instead of reporting plain success.
    if (res?.saved === false) {
      meshtasticRadioError.value =
        'These settings were not saved to config.toml (no config file is set), so they ' +
        'will be lost when the BBS restarts.'
    }
  } catch (e: any) {
    meshtasticRadioError.value = e?.message ?? 'failed to save meshtastic radio config'
  } finally {
    meshtasticRadioSaving.value = false
  }
}

// ── Meshtastic device (owner + security) ─────────────────────────────────────

interface MeshtasticOwnerData {
  id: string
  long_name: string
  short_name: string
  public_key_hex: string
}

interface MeshtasticSecurityData {
  public_key_hex: string
  admin_channel_enabled: boolean
}

const meshtasticOwnerLoading = ref(false)
const meshtasticOwnerSaving = ref(false)
const meshtasticOwnerError = ref<string | null>(null)
const meshtasticOwnerOk = ref<string | null>(null)
const meshtasticOwner = ref<MeshtasticOwnerData | null>(null)
const meshtasticLongName = ref('')
const meshtasticShortName = ref('')

const meshtasticSecurityLoading = ref(false)
const meshtasticSecurityError = ref<string | null>(null)
const meshtasticSecurity = ref<MeshtasticSecurityData | null>(null)

async function loadMeshtasticOwner(opts: { silent?: boolean } = {}) {
  meshtasticOwnerLoading.value = true
  meshtasticOwnerError.value = null
  meshtasticOwnerOk.value = null
  try {
    const r = await api.get<MeshtasticOwnerData>('/api/v1/meshtastic-owner')
    meshtasticOwner.value = r
    meshtasticLongName.value = r.long_name
    meshtasticShortName.value = r.short_name
    if (!opts.silent) meshtasticOwnerOk.value = 'Loaded from device.'
  } catch (e: any) {
    if (!opts.silent) {
      meshtasticOwnerError.value = e?.message ?? 'failed to load device owner info'
    }
  } finally {
    meshtasticOwnerLoading.value = false
  }
}

async function saveMeshtasticOwner() {
  meshtasticOwnerSaving.value = true
  meshtasticOwnerError.value = null
  meshtasticOwnerOk.value = null
  try {
    const res = await api.patch<any>('/api/v1/meshtastic-owner', {
      long_name: meshtasticLongName.value || null,
      short_name: meshtasticShortName.value || null,
    })
    if (res?.applied === false) {
      meshtasticOwnerOk.value = 'Saved. The device is not connected right now; this name will be applied automatically the next time the BBS connects to it.'
    } else if (res?.confirmed && res?.device_owner) {
      meshtasticOwner.value = res.device_owner
      meshtasticLongName.value = res.device_owner.long_name
      meshtasticShortName.value = res.device_owner.short_name
      meshtasticOwnerOk.value = 'Applied and confirmed on device.'
    } else {
      meshtasticOwnerOk.value = res?.message ?? 'Name sent. Use "Load from device" shortly to confirm.'
    }
  } catch (e: any) {
    meshtasticOwnerError.value = e?.message ?? 'failed to save device owner info'
  } finally {
    meshtasticOwnerSaving.value = false
  }
}

async function loadMeshtasticSecurity() {
  meshtasticSecurityLoading.value = true
  meshtasticSecurityError.value = null
  try {
    const r = await api.get<MeshtasticSecurityData>('/api/v1/meshtastic-security')
    meshtasticSecurity.value = r
  } catch (e: any) {
    meshtasticSecurityError.value = e?.message ?? 'failed to load security config'
  } finally {
    meshtasticSecurityLoading.value = false
  }
}

// Populate radio + owner + security in a single call from the cached snapshot
// (captured during the last connect-time sync). Used on page load — no buttons,
// no device round-trip. Silent: stays quiet if the transport isn't connected.
async function loadMeshtasticSnapshot() {
  try {
    const s = await api.get<any>('/api/v1/meshtastic-device')
    if (s?.lora) applyMeshtasticRadioFields(s.lora)
    // What config.toml pins decides the dropdown, not what the radio is on:
    // a radio can be on a preset the BBS doesn't manage.
    applyMeshtasticPin(s)
    if (s?.owner) {
      meshtasticOwner.value = s.owner
      meshtasticLongName.value = s.owner.long_name
      meshtasticShortName.value = s.owner.short_name
    }
    if (s?.security) meshtasticSecurity.value = s.security
  } catch {
    // No transport / not connected — leave sections at their defaults.
  }
}

// Manual "refresh from device": live reads against the device, one section at a
// time (only one admin op may be in flight). Surfaces errors, unlike the load.
const meshtasticRefreshing = ref(false)
async function refreshMeshtasticDevice() {
  meshtasticRefreshing.value = true
  try {
    await loadMeshtasticRadio()
    await loadMeshtasticOwner()
    await loadMeshtasticSecurity()
  } finally {
    meshtasticRefreshing.value = false
  }
}

// Reboot the radio (forces a boot-time NodeInfo broadcast so neighbours
// re-acquire the node). The device drops off for ~30s.
const meshtasticRebooting = ref(false)
const meshtasticRebootMsg = ref<string | null>(null)
async function rebootMeshtasticRadio() {
  if (!confirm('Reboot the Meshtastic radio? It drops off the mesh for ~30s, then re-announces itself to neighbours on boot.')) return
  meshtasticRebooting.value = true
  meshtasticRebootMsg.value = null
  try {
    const res = await api.post<any>('/api/v1/meshtastic-reboot', {})
    meshtasticRebootMsg.value = res?.message ?? 'Reboot requested.'
  } catch (e: any) {
    meshtasticRebootMsg.value = e?.message ?? 'failed to reboot radio'
  } finally {
    meshtasticRebooting.value = false
  }
}

// ── Node identity ─────────────────────────────────────────────────────────────

interface NodeIdentityData {
  pubkey: string | null
}

const nodeIdentity = ref<NodeIdentityData | null>(null)
const nodeIdentityLoading = ref(false)
const nodeIdentityError = ref<string | null>(null)

// Export state
const exportedKey = ref<string | null>(null)
const exportKeyLoading = ref(false)
const exportKeyError = ref<string | null>(null)
const exportKeyVisible = ref(false)

// Inline node-key edit state (replaces the old separate import form)
const editingNodeKey = ref(false)
const nodeKeyInput = ref('')
const nodeKeyLoading = ref(false)
const nodeKeyOk = ref<string | null>(null)
const nodeKeyError = ref<string | null>(null)

function startEditNodeKey() {
  nodeKeyInput.value = ''
  nodeKeyOk.value = null
  nodeKeyError.value = null
  editingNodeKey.value = true
}

function cancelEditNodeKey() {
  editingNodeKey.value = false
  nodeKeyInput.value = ''
  nodeKeyOk.value = null
  nodeKeyError.value = null
}

function validateHex64(value: string): string | null {
  const h = value.trim()
  if (h.length !== 64) return `Must be exactly 64 hex characters (${h.length} given).`
  if (!/^[0-9a-fA-F]+$/.test(h)) return 'Contains invalid characters. Only 0-9 and a-f are allowed.'
  return null
}

const nodeKeyInputError = computed(() => {
  if (!nodeKeyInput.value.trim()) return null
  return validateHex64(nodeKeyInput.value)
})

async function loadNodeIdentity() {
  nodeIdentityLoading.value = true
  nodeIdentityError.value = null
  try {
    const r = await api.get<NodeIdentityData>('/api/v1/node-identity')
    nodeIdentity.value = r
  } catch (e: any) {
    nodeIdentityError.value = e?.message ?? 'failed to load node identity'
  } finally {
    nodeIdentityLoading.value = false
  }
}

async function exportNodeKey() {
  exportKeyLoading.value = true
  exportKeyError.value = null
  exportedKey.value = null
  try {
    const r = await api.post<{ key: string }>('/api/v1/node-identity/export-key', {})
    exportedKey.value = r.key
    exportKeyVisible.value = false
  } catch (e: any) {
    exportKeyError.value = e?.message ?? 'failed to export key'
  } finally {
    exportKeyLoading.value = false
  }
}

async function saveNodeKey() {
  nodeKeyOk.value = null
  nodeKeyError.value = null
  const err = validateHex64(nodeKeyInput.value)
  if (err) { nodeKeyError.value = err; return }
  const hex = nodeKeyInput.value.trim()
  nodeKeyLoading.value = true
  try {
    await api.post('/api/v1/node-identity/import-key', { key: hex })
    nodeKeyOk.value = 'Node key saved. The public key will update on the next mesh connection.'
    nodeKeyInput.value = ''
    editingNodeKey.value = false
    await loadNodeIdentity()
  } catch (e: any) {
    nodeKeyError.value = e?.message ?? 'failed to save node key'
  } finally {
    nodeKeyLoading.value = false
  }
}

function copyToClipboard(text: string) {
  navigator.clipboard.writeText(text).catch(() => {})
}

// Which settings tab is visible. Sections are grouped by area so the two
// MeshCore pieces (radio + identity) and the two Meshtastic pieces (radio +
// device) live together instead of being interleaved.
type SettingsTab = 'general' | 'meshcore' | 'meshtastic' | 'system'
const settingsTab = ref<SettingsTab>('general')
const SETTINGS_TABS: { id: SettingsTab; label: string }[] = [
  { id: 'general', label: 'General' },
  { id: 'meshcore', label: 'MeshCore' },
  { id: 'meshtastic', label: 'Meshtastic' },
  { id: 'system', label: 'System' },
]

onMounted(() => {
  load()
  loadRooms()
  loadAccessPolicy()
  loadRadioConfig()
  loadNodeIdentity()
  loadMeshtasticSnapshot()
})
</script>

<template>
  <div class="page">
    <header class="page-header">
      <div>
        <h1>settings</h1>
        <p class="muted small">
          Editing
          <code v-if="configFile">{{ configFile }}</code>
          <span v-else>config file</span>.
          Most changes require a server restart to take effect.
        </p>
      </div>
    </header>

    <div v-if="loadError" class="notice error-notice">{{ loadError }}</div>

    <div v-if="!loadError && !writable && !loading" class="notice warn-notice">
      <p><strong>Config file is not writable by the server process.</strong> Changes cannot be saved.</p>
      <p class="hint-block">Fix this by running one of the following as root, then restarting the service:</p>
      <pre v-if="configFile">chown &lt;service-user&gt; {{ configFile }}
  # or, to make it group-writable:
chmod g+w {{ configFile }}</pre>
      <pre v-else>chown &lt;service-user&gt; /etc/supply-drop-bbs/config.toml</pre>
      <p class="hint-block">Replace <code>&lt;service-user&gt;</code> with the user the server process runs as (e.g. <code>supply-drop-bbs</code>, <code>www-data</code>).</p>
    </div>

    <div v-if="saveOk" class="notice ok-notice">{{ saveOk }}</div>
    <div v-if="saveError" class="notice error-notice">{{ saveError }}</div>

    <nav v-if="!loadError" class="settings-tabs" role="tablist">
      <button
        v-for="t in SETTINGS_TABS"
        :key="t.id"
        type="button"
        role="tab"
        :class="{ active: settingsTab === t.id }"
        :aria-selected="settingsTab === t.id"
        @click="settingsTab = t.id"
      >
        {{ t.label }}
      </button>
    </nav>

    <form v-if="!loadError" @submit.prevent="save" class="settings-form" novalidate>

      <!-- BBS Identity -->
      <section v-show="settingsTab === 'general'" class="card">
        <h2>BBS identity</h2>

        <div class="field" :class="{ 'has-error': validationErrors.bbs_name }">
          <label>Name</label>
          <input v-model="form.bbs_name" type="text" @input="bbsNameHasHiddenCodepoints = false" />
          <p v-if="validationErrors.bbs_name" class="field-error">{{ validationErrors.bbs_name }}</p>
          <p v-else-if="bbsNameHasHiddenCodepoints" class="field-error">
            This name contains hidden formatting characters (e.g. a right-to-left override) that
            are stripped before it's actually broadcast over the mesh — what's saved here and
            what nearby nodes see may not match. Retype the name to clear this.
          </p>
          <p v-else class="hint">Display name shown to users on connect. Also the MeshCore advert
            name — max 31 bytes (23 if sharing GPS location below); emoji count as several bytes
            each.</p>
        </div>

        <div class="field" :class="{ 'has-error': validationErrors.bbs_starting_room }">
          <label>Starting room</label>
          <select v-if="rooms.length" v-model="form.bbs_starting_room">
            <option
              v-if="form.bbs_starting_room && !rooms.includes(form.bbs_starting_room)"
              :value="form.bbs_starting_room"
            >{{ form.bbs_starting_room }}</option>
            <option v-for="r in rooms" :key="r" :value="r">{{ r }}</option>
          </select>
          <input v-else v-model="form.bbs_starting_room" type="text" :placeholder="roomsLoading ? 'loading rooms…' : 'e.g. Lobby'" />
          <p v-if="validationErrors.bbs_starting_room" class="field-error">{{ validationErrors.bbs_starting_room }}</p>
          <p v-else class="hint">Room a newly logged-in user lands in.</p>
        </div>

        <div class="field">
          <label>Welcome message</label>
          <textarea v-model="form.bbs_welcome_msg" rows="2"></textarea>
          <p class="hint"><code>{name}</code> expands to the BBS name.</p>
        </div>

        <div class="field" :class="{ 'has-error': validationErrors.bbs_timezone }">
          <label>Timezone</label>
          <select v-if="timezones.length" v-model="form.bbs_timezone">
            <option
              v-if="form.bbs_timezone && !timezones.includes(form.bbs_timezone)"
              :value="form.bbs_timezone"
            >{{ form.bbs_timezone }}</option>
            <option v-for="tz in timezones" :key="tz" :value="tz">{{ tz }}</option>
          </select>
          <input
            v-else
            v-model="form.bbs_timezone"
            type="text"
            placeholder="e.g. America/New_York"
          />
          <p v-if="validationErrors.bbs_timezone" class="field-error">{{ validationErrors.bbs_timezone }}</p>
          <p v-else class="hint">IANA timezone name. Used for display timestamps.</p>
        </div>
      </section>

      <!-- GPS location -->
      <section v-show="settingsTab === 'general'" class="card">
        <h2>GPS location</h2>
        <p class="hint">
          When set, the mesh transport sends your coordinates to the radio on connect.
          <strong>Takes effect on the next mesh transport reconnect. No restart needed.</strong>
        </p>
        <div class="field checkbox-field">
          <label>
            <input type="checkbox" v-model="form.location_enabled" />
            Set GPS coordinates
          </label>
        </div>
        <div v-if="form.location_enabled" class="field-row">
          <div class="field" :class="{ 'has-error': validationErrors.location_latitude }">
            <label>Latitude</label>
            <input v-model="form.location_latitude" type="number" step="any" min="-90" max="90"
              placeholder="e.g. 37.7749" />
            <p v-if="validationErrors.location_latitude" class="field-error">{{ validationErrors.location_latitude }}</p>
          </div>
          <div class="field" :class="{ 'has-error': validationErrors.location_longitude }">
            <label>Longitude</label>
            <input v-model="form.location_longitude" type="number" step="any" min="-180" max="180"
              placeholder="e.g. -122.4194" />
            <p v-if="validationErrors.location_longitude" class="field-error">{{ validationErrors.location_longitude }}</p>
          </div>
        </div>
        <div class="field checkbox-field">
          <label>
            <input type="checkbox" v-model="form.location_share_in_advert" />
            Share Position in Advert
          </label>
          <p class="hint">
            Broadcast these coordinates to the mesh so your node appears on MeshCore maps.
            Uncheck to keep the BBS aware of its own location without publishing it —
            matches the same checkbox in the official MeshCore app. Has no effect while
            "Set GPS coordinates" above is off. Tightens the BBS name's advert byte limit
            from 31 to 23 (see the Name field above).
          </p>
        </div>
      </section>

      <!-- Backup -->
      <section v-show="settingsTab === 'system'" class="card">
        <h2>Automatic backups</h2>
        <div class="field checkbox-field">
          <label>
            <input type="checkbox" v-model="form.backup_enabled" />
            Enable automatic periodic backups
          </label>
        </div>
        <div class="field-row">
          <div class="field" :class="{ 'has-error': validationErrors.backup_interval_hours }">
            <label>Interval (hours)</label>
            <input v-model.number="form.backup_interval_hours" type="number" min="1" max="168" />
            <p v-if="validationErrors.backup_interval_hours" class="field-error">{{ validationErrors.backup_interval_hours }}</p>
          </div>
          <div class="field" :class="{ 'has-error': validationErrors.backup_keep_daily }">
            <label>Keep daily backups</label>
            <input v-model.number="form.backup_keep_daily" type="number" min="0" max="365" />
            <p v-if="validationErrors.backup_keep_daily" class="field-error">{{ validationErrors.backup_keep_daily }}</p>
          </div>
          <div class="field" :class="{ 'has-error': validationErrors.backup_keep_weekly }">
            <label>Keep weekly backups</label>
            <input v-model.number="form.backup_keep_weekly" type="number" min="0" max="52" />
            <p v-if="validationErrors.backup_keep_weekly" class="field-error">{{ validationErrors.backup_keep_weekly }}</p>
          </div>
        </div>
      </section>

      <!-- Security -->
      <section v-show="settingsTab === 'system'" class="card">
        <h2>Security</h2>
        <div class="field-row">
          <div class="field" :class="{ 'has-error': validationErrors.security_session_web_hours }">
            <label>Web session lifetime (hours)</label>
            <input v-model.number="form.security_session_web_hours" type="number" min="1" max="8760" />
            <p v-if="validationErrors.security_session_web_hours" class="field-error">{{ validationErrors.security_session_web_hours }}</p>
          </div>
          <div class="field" :class="{ 'has-error': validationErrors.security_session_mesh_days }">
            <label>Mesh session lifetime (days)</label>
            <input v-model.number="form.security_session_mesh_days" type="number" min="1" max="365" />
            <p v-if="validationErrors.security_session_mesh_days" class="field-error">{{ validationErrors.security_session_mesh_days }}</p>
            <p v-else class="hint">Mesh sessions persist longer, since radio users disconnect frequently.</p>
          </div>
        </div>
        <div class="field-row">
          <div class="field" :class="{ 'has-error': validationErrors.security_login_rate_per_min }">
            <label>Max login attempts / min</label>
            <input v-model.number="form.security_login_rate_per_min" type="number" min="1" max="100" />
            <p v-if="validationErrors.security_login_rate_per_min" class="field-error">{{ validationErrors.security_login_rate_per_min }}</p>
          </div>
          <div class="field" :class="{ 'has-error': validationErrors.security_command_rate_per_min }">
            <label>Max commands / min / session</label>
            <input v-model.number="form.security_command_rate_per_min" type="number" min="1" max="600" />
            <p v-if="validationErrors.security_command_rate_per_min" class="field-error">{{ validationErrors.security_command_rate_per_min }}</p>
          </div>
        </div>
      </section>

      <!-- Logging -->
      <section v-show="settingsTab === 'system'" class="card">
        <h2>Logging</h2>
        <div class="field">
          <label>Log level</label>
          <select v-model="form.logging_level">
            <option v-for="l in LOG_LEVELS" :key="l" :value="l">{{ l }}</option>
          </select>
          <p class="hint">Takes effect immediately. No restart needed.</p>
        </div>
      </section>

      <!-- Access policy -->
      <section v-show="settingsTab === 'general'" class="card">
        <h2>Access policy</h2>
        <p class="hint">
          Controls how new registrations are handled. Changes take effect
          immediately, no restart required. See also the in-BBS
          <code>OPENACCESS</code> / <code>CLOSEACCESS</code> / <code>GUESTROOM</code> commands.
        </p>

        <div v-if="accessPolicyError" class="notice error-notice">{{ accessPolicyError }}</div>
        <div v-if="accessPolicySaveOk" class="notice ok-notice">{{ accessPolicySaveOk }}</div>
        <div v-if="accessPolicySaveError" class="notice error-notice">{{ accessPolicySaveError }}</div>

        <div class="field checkbox-field">
          <label>
            <input type="checkbox" v-model="apRequireVerify" :disabled="accessPolicyLoading" />
            Require sysop verification before users can access rooms
          </label>
          <p class="hint">
            Uncheck for SHTF mode: new users get full access immediately on
            registration. When unchecked, the guest room (below) still exists but
            has no access restriction.
          </p>
        </div>

        <div class="field checkbox-field">
          <label>
            <input type="checkbox" v-model="apGuestRoomEnabled" :disabled="accessPolicyLoading" />
            Allow unverified users to access a guest room
          </label>
          <p class="hint">
            Unverified users can only read and post in the named room.
            The room is created automatically on startup if it does not exist.
          </p>
        </div>

        <div v-if="apGuestRoomEnabled" class="field" :class="{ 'has-error': guestRoomNameMissing }">
          <label>Guest room name</label>
          <input
            v-model="apGuestRoom"
            type="text"
            placeholder="e.g. Guests"
            :disabled="accessPolicyLoading"
            style="max-width: 260px"
          />
          <p v-if="guestRoomNameMissing" class="field-error">{{ GUEST_ROOM_ERROR }}</p>
          <p v-else-if="accessPolicy?.guest_room_id != null" class="hint">
            Room ID: {{ accessPolicy.guest_room_id }}
          </p>
        </div>

        <div class="actions">
          <button
            type="button"
            :disabled="accessPolicySaving || accessPolicyLoading || guestRoomNameMissing"
            @click="saveAccessPolicy"
          >
            {{ accessPolicySaving ? 'saving…' : 'save access policy' }}
          </button>
        </div>
      </section>

      <!-- MeshCore Radio — shown for all MeshCore connection types -->
      <section v-if="radioConfig" v-show="settingsTab === 'meshcore'" class="card">
        <h2>MeshCore radio</h2>
        <p class="hint">
          LoRa parameters and routing settings for the MeshCore companion device.
          <strong>Save</strong> records them in config.toml. The BBS applies them to
          the device automatically on every connect (skipped when they already
          match, so a restart with no changes is a no-op). Use
          <strong>Apply to device</strong> to push the LoRa parameters immediately,
          without restarting.
        </p>

        <div v-if="radioError" class="notice error-notice">{{ radioError }}</div>
        <div v-if="radioSaveOk" class="notice ok-notice">{{ radioSaveOk }}</div>
        <div v-if="radioSaveError" class="notice error-notice">{{ radioSaveError }}</div>
        <div v-if="radioApplyOk" class="notice ok-notice">{{ radioApplyOk }}</div>
        <div v-if="radioApplyError" class="notice error-notice">{{ radioApplyError }}</div>

        <div class="field">
          <label>Region preset</label>
          <select v-model="radioPreset" @change="onRadioPresetChange" :disabled="radioLoading" style="max-width: 320px">
            <option value="">(select a preset to fill values below)</option>
            <option
              v-if="radioPreset && !radioPresets.some(p => p.name === radioPreset)"
              :value="radioPreset"
            >{{ radioPreset }}</option>
            <option v-for="p in radioPresets" :key="p.name" :value="p.name">{{ p.name }}</option>
          </select>
          <p class="hint">Selecting a preset fills in the parameters below. You can then adjust individual values.</p>
        </div>

        <div class="field">
          <label>Routing path width</label>
          <select v-model.number="radioPathBytes" :disabled="radioLoading" style="max-width: 220px">
            <option :value="3">3-byte (recommended)</option>
            <option :value="2">2-byte</option>
          </select>
          <p class="hint">
            Bytes each hop adds to a flooded packet's routing path. More bytes make
            path-hash collisions (mis-routes) less likely on a dense mesh, at a little
            more airtime per packet. Applied to the device on every connect,
            regardless of connection type. Has no effect on firmware too old to report
            SelfInfo on connect; the device keeps its own default in that case.
          </p>
        </div>

        <div class="field">
          <label>Advert region (optional)</label>
          <input
            v-model="radioAdvertScope"
            type="text"
            maxlength="31"
            placeholder="e.g. usa"
            :disabled="radioLoading"
            style="max-width: 320px"
          />
          <p class="hint">
            A MeshCore region name that keeps the BBS's adverts inside that region.
            Leave blank to change nothing (a scope set in the MeshCore app stays as it
            is). Set on the radio at the next connect, so restart the BBS after
            changing it. It also scopes the floods the radio starts when it has no
            path to someone (the first reply to a new user, logins). A repeater passes
            a scoped flood on only if it carries that exact region, so pick one every
            repeater between the BBS and your users carries: a region your
            communities share, not the narrowest one. Clearing it here does not clear
            a scope already on the radio; use the MeshCore app for that.
          </p>
        </div>

        <div class="field-row">
          <div class="field">
            <label>Frequency (Hz)</label>
            <input v-model.number="radioFrequencyHz" type="number" min="1" placeholder="e.g. 910525000" :disabled="radioLoading" />
            <p class="hint">e.g. 910525000 for 910.525 MHz</p>
          </div>
          <div class="field">
            <label>Bandwidth (Hz)</label>
            <input v-model.number="radioBandwidthHz" type="number" min="1" placeholder="e.g. 62500" :disabled="radioLoading" />
            <p class="hint">e.g. 62500 for 62.5 kHz</p>
          </div>
        </div>
        <div class="field-row">
          <div class="field">
            <label>Spreading factor (7–12)</label>
            <input v-model.number="radioSpreadingFactor" type="number" min="7" max="12" :disabled="radioLoading" />
          </div>
          <div class="field">
            <label>Coding rate (5–8)</label>
            <input v-model.number="radioCodingRate" type="number" min="5" max="8" :disabled="radioLoading" />
            <p class="hint">Denominator: 5 = 4/5, 8 = 4/8</p>
          </div>
          <div class="field">
            <label>TX power (dBm)</label>
            <input v-model.number="radioTxPowerDbm" type="number" min="-10" max="30" :disabled="radioLoading" />
            <p class="hint">-10 to 30 is a UI guardrail, not a verified limit for every MeshCore device. Check your radio's documentation for its actual range.</p>
          </div>
        </div>

        <div class="actions">
          <button type="button" :disabled="radioSaving || radioLoading || !writable" @click="saveRadioConfig">
            {{ radioSaving ? 'saving…' : 'save radio config' }}
          </button>
          <button type="button" :disabled="radioApplying || radioLoading || !radioConfig" @click="applyRadioConfig">
            {{ radioApplying ? 'applying…' : 'apply to device' }}
          </button>
          <span v-if="!writable" class="hint">config file is not writable</span>
        </div>
      </section>

      <!-- Meshtastic radio -->
      <section v-show="settingsTab === 'meshtastic'" class="card">
        <h2>Meshtastic radio</h2>
        <p class="hint">
          LoRa radio configuration for the connected Meshtastic device.
          Use <strong>Load from device</strong> to read the current settings,
          edit them, then <strong>Save to device</strong> to push them back.
        </p>

        <div v-if="meshtasticRadioError" class="notice error-notice">{{ meshtasticRadioError }}</div>
        <div v-if="meshtasticRadioOk" class="notice ok-notice">{{ meshtasticRadioOk }}</div>

        <!-- Region and modem preset — dropdowns -->
        <div class="field-row">
          <div class="field">
            <label>Region</label>
            <select v-model.number="meshtasticRegion" :disabled="meshtasticRadioLoading">
              <option
                v-if="!MESHTASTIC_REGIONS.some(r => r.value === meshtasticRegion)"
                :value="meshtasticRegion"
              >Unknown region ({{ meshtasticRegion }})</option>
              <option
                v-for="r in meshtasticRegionOptions"
                :key="r.value"
                :value="r.value"
                :disabled="r.value === 0"
              >
                {{ r.label }}
              </option>
            </select>
          </div>
          <div class="field">
            <label>Modem preset</label>
            <select v-model.number="meshtasticPresetChoice" :disabled="meshtasticRadioLoading">
              <option :value="MESHTASTIC_DONT_MANAGE">
                Don't manage (keep the radio's modem settings)
              </option>
              <option v-for="p in MESHTASTIC_PRESETS" :key="p.value" :value="p.value">
                {{ p.label }}
              </option>
            </select>
            <p v-if="meshtasticPresetChoice !== MESHTASTIC_DONT_MANAGE" class="hint">
              The BBS puts the radio on this preset and keeps it there each time it
              connects. Bandwidth, spreading factor, and coding rate are set by the preset.
            </p>
            <p v-else class="hint">
              The BBS leaves the radio's modem settings alone.
              <template v-if="!meshtasticRadioLoaded">Use "refresh from device" to see them.</template>
              <template v-else-if="meshtasticUsePreset">
                The radio is on preset
                {{ MESHTASTIC_PRESETS.find(p => p.value === meshtasticModemPreset)?.label.split(':')[0]
                   ?? `#${meshtasticModemPreset}` }}.
              </template>
              <template v-else>
                The radio uses custom modem settings
                (bandwidth {{ meshtasticCustomBwKhz(meshtasticBandwidth) ?? '?' }} kHz,
                spreading factor {{ meshtasticSpreadFactor }}, coding rate 4/{{ meshtasticCodingRate }}).
              </template>
            </p>
          </div>
        </div>
        <div class="field-row">
          <div class="field">
            <label>TX power (dBm)</label>
            <input v-model.number="meshtasticTxPower" type="number" :disabled="meshtasticRadioLoading" />
          </div>
          <div class="field">
            <label>Hop limit</label>
            <input v-model.number="meshtasticHopLimit" type="number" min="0" max="7" :disabled="meshtasticRadioLoading" />
          </div>
          <div class="field">
            <label>Frequency (MHz)</label>
            <input
              v-model.number="meshtasticFreqInput"
              type="number"
              step="0.001"
              :disabled="meshtasticRadioLoading"
            />
            <p class="hint">
              <template v-if="meshtasticOverrideFrequency && meshtasticOverrideFrequency !== 0">
                Overriding the region default.
              </template>
              <template v-else-if="meshtasticDerivedFreq !== null">
                Derived from region + modem settings. Edit to override.
              </template>
              <template v-else-if="meshtasticRegion === 0">
                Select a region to see the operating frequency.
              </template>
              <template v-else>
                The operating frequency isn't shown for this region or modem setting.
              </template>
            </p>
          </div>
        </div>
        <div class="field-row">
          <div class="field" style="display:flex;flex-direction:column;gap:0.5rem;">
            <label style="display:flex;align-items:center;gap:0.5rem;">
              <input type="checkbox" v-model="meshtasticTxEnabled" :disabled="meshtasticRadioLoading" />
              TX enabled
            </label>
            <label style="display:flex;align-items:center;gap:0.5rem;">
              <input type="checkbox" v-model="meshtasticRxBoostedGain" :disabled="meshtasticRadioLoading" />
              RX boosted gain
            </label>
            <label style="display:flex;align-items:center;gap:0.5rem;">
              <input type="checkbox" v-model="meshtasticIgnoreMqtt" :disabled="meshtasticRadioLoading" />
              Ignore MQTT
            </label>
          </div>
        </div>

        <div class="actions">
          <button
            type="button"
            :disabled="meshtasticRadioLoading || meshtasticRadioSaving || !meshtasticRadioLoaded || !meshtasticPinKnown || !writable"
            @click="saveMeshtasticRadio"
          >
            {{ meshtasticRadioSaving ? 'saving…' : 'save to device' }}
          </button>
          <button type="button" class="secondary" :disabled="meshtasticRefreshing" @click="refreshMeshtasticDevice">
            {{ meshtasticRefreshing ? 'refreshing…' : 'refresh from device' }}
          </button>
          <span v-if="!writable" class="hint">
            config file is not available or not writable, so radio settings can't be saved
          </span>
          <span v-else-if="meshtasticRadioLoaded && meshtasticPinKnown" class="hint">Values shown are from the last device sync. Refresh to re-read live.</span>
          <span v-else class="hint">
            Use "refresh from device" to load the radio's current settings and the
            BBS's saved preset before saving.
          </span>
        </div>
      </section>

      <!-- Meshtastic device — owner info and PKC key -->
      <section v-show="settingsTab === 'meshtastic'" class="card">
        <h2>Meshtastic device <span class="badge">Meshtastic</span></h2>
        <p class="hint">
          Node identity and PKC (public-key cryptography) settings for the connected
          Meshtastic radio. The public key is derived from the device's private key and is
          broadcast on the mesh so other nodes can send you encrypted direct messages.
        </p>

        <!-- Owner / node name -->
        <h3 style="margin: 1rem 0 0.5rem">Node name</h3>
        <div v-if="meshtasticOwnerError" class="notice error-notice">{{ meshtasticOwnerError }}</div>
        <div v-if="meshtasticOwnerOk" class="notice ok-notice">{{ meshtasticOwnerOk }}</div>

        <div class="field-row">
          <div v-if="meshtasticOwner" class="field">
            <label>Node ID</label>
            <code style="display:block;padding:0.3rem 0;">{{ meshtasticOwner.id }}</code>
          </div>
          <div class="field">
            <label>Long name</label>
            <input v-model="meshtasticLongName" type="text" maxlength="39" :disabled="meshtasticOwnerLoading" />
          </div>
          <div class="field">
            <label>Short name <span class="hint" style="display:inline">(≤ 4 chars)</span></label>
            <input v-model="meshtasticShortName" type="text" maxlength="4" :disabled="meshtasticOwnerLoading" />
          </div>
        </div>
        <p class="hint">
          Saved to config.toml and pushed to the device. Applied automatically on the next
          connect even if the device is offline now.
        </p>

        <div class="actions" style="margin-top:0.75rem;">
          <button type="button" :disabled="meshtasticOwnerLoading || meshtasticOwnerSaving" @click="saveMeshtasticOwner">
            {{ meshtasticOwnerSaving ? 'saving…' : 'save to device' }}
          </button>
        </div>

        <!-- PKC public key -->
        <h3 style="margin: 1.5rem 0 0.5rem">Public key (PKC)</h3>
        <div v-if="meshtasticSecurityError" class="notice error-notice">{{ meshtasticSecurityError }}</div>

        <div v-if="meshtasticSecurity" class="field">
          <label>Public key (Curve25519, hex)</label>
          <div class="key-display">
            <code class="key-hex">{{ meshtasticSecurity.public_key_hex || '(not set)' }}</code>
            <button
              v-if="meshtasticSecurity.public_key_hex"
              type="button"
              class="icon-btn"
              title="Copy public key"
              @click="copyToClipboard(meshtasticSecurity.public_key_hex)"
            >⎘</button>
          </div>
          <p class="hint" style="margin-top:0.3rem;">
            Admin channel: <strong>{{ meshtasticSecurity.admin_channel_enabled ? 'enabled' : 'disabled' }}</strong>.
            To manage the private key or admin keys, use the Meshtastic app or meshtasticd CLI.
          </p>
        </div>
        <div v-else class="muted" style="margin:0.5rem 0;">
          {{ meshtasticSecurityLoading ? 'Loading…' : 'Not available. Device not connected, or use "Refresh from device" above.' }}
        </div>

        <h3 style="margin: 1.5rem 0 0.5rem">Re-announce</h3>
        <p class="hint">
          Reboot the radio to force a fresh NodeInfo broadcast so neighbouring nodes
          re-acquire this BBS. Use this if the BBS disappears from another node's list.
          The radio also re-announces automatically about once an hour.
        </p>
        <div v-if="meshtasticRebootMsg" class="notice ok-notice">{{ meshtasticRebootMsg }}</div>
        <div class="actions" style="margin-top:0.5rem;">
          <button type="button" class="secondary" :disabled="meshtasticRebooting" @click="rebootMeshtasticRadio">
            {{ meshtasticRebooting ? 'rebooting…' : 'reboot radio (re-announce)' }}
          </button>
        </div>
      </section>

      <!-- Node identity -->
      <section v-show="settingsTab === 'meshcore'" class="card">
        <h2>Node identity <span class="badge">MeshCore</span></h2>
        <p class="hint">
          The <strong>MeshCore</strong> companion device's identity keypair. The public key
          identifies your node on the MeshCore mesh network and is shared with other stations
          to contact you. Use <strong>Set node key</strong> to paste a known 64-character hex
          key (e.g. when migrating to new hardware). Export the private key for backup before a
          firmware flash. <strong>Keep the private key secret.</strong>
          For Meshtastic PKC keys, see the <em>Meshtastic device</em> section below.
        </p>

        <div v-if="nodeIdentityError" class="notice error-notice">{{ nodeIdentityError }}</div>

        <!-- Public key display + inline edit -->
        <div class="field">
          <label>Public key</label>
          <div v-if="!editingNodeKey" class="key-display">
            <code v-if="nodeIdentity?.pubkey" class="key-hex">{{ nodeIdentity.pubkey }}</code>
            <span v-else-if="nodeIdentityLoading" class="muted">loading…</span>
            <span v-else class="muted">not connected, start the mesh transport to read the device key</span>
            <button
              v-if="nodeIdentity?.pubkey"
              type="button"
              class="icon-btn"
              title="Copy public key"
              @click="copyToClipboard(nodeIdentity!.pubkey!)"
            >⎘</button>
            <button
              type="button"
              class="icon-btn"
              title="Set node key"
              style="margin-left: 0.25rem"
              @click="startEditNodeKey"
            >✏️</button>
          </div>

          <!-- Inline edit form -->
          <div v-if="editingNodeKey" style="display: flex; flex-direction: column; gap: 0.5rem; margin-top: 0.25rem">
            <div class="notice warn-notice" style="font-size: 0.85em">
              ⚠ Setting a new node key replaces the device's current identity on the mesh.
              Back up the current private key first if you may need to restore it.
            </div>
            <input
              v-model="nodeKeyInput"
              type="text"
              placeholder="paste 64-character hex node key"
              style="max-width: 480px; font-family: monospace; font-size: 0.85em"
              autocomplete="off"
              spellcheck="false"
              autofocus
            />
            <div v-if="nodeKeyInputError" class="notice error-notice" style="font-size: 0.85em">{{ nodeKeyInputError }}</div>
            <div v-if="nodeKeyError" class="notice error-notice">{{ nodeKeyError }}</div>
            <div class="actions" style="padding-top: 0">
              <button
                type="button"
                :disabled="nodeKeyLoading || !nodeKeyInput.trim() || !!nodeKeyInputError"
                @click="saveNodeKey"
              >{{ nodeKeyLoading ? 'saving…' : 'set node key' }}</button>
              <button type="button" class="secondary" :disabled="nodeKeyLoading" @click="cancelEditNodeKey">cancel</button>
            </div>
          </div>

          <div v-if="nodeKeyOk" class="notice ok-notice" style="margin-top: 0.5rem">{{ nodeKeyOk }}</div>
        </div>

        <!-- Export private key -->
        <div class="field">
          <label>Private key backup</label>
          <div v-if="exportedKey" class="key-display">
            <code v-if="exportKeyVisible" class="key-hex">{{ exportedKey }}</code>
            <span v-else class="muted key-hex">••••••••••••••••••••••••••••••••••••••••••••••••••••••••••••••••</span>
            <button type="button" class="icon-btn" :title="exportKeyVisible ? 'Hide' : 'Reveal'" @click="exportKeyVisible = !exportKeyVisible">
              {{ exportKeyVisible ? '🙈' : '👁' }}
            </button>
            <button v-if="exportKeyVisible" type="button" class="icon-btn" title="Copy private key" @click="copyToClipboard(exportedKey!)">⎘</button>
          </div>
          <div v-if="exportKeyError" class="notice error-notice" style="margin-top: 0.4rem">{{ exportKeyError }}</div>
          <div class="actions" style="padding-top: 0.4rem">
            <button type="button" class="secondary" :disabled="exportKeyLoading" @click="exportNodeKey">
              {{ exportKeyLoading ? 'exporting…' : 'export private key' }}
            </button>
          </div>
        </div>
      </section>

      <!-- Service restart -->
      <section v-show="settingsTab === 'system'" class="card">
        <h2>Service</h2>
        <p class="hint">
          Restart the systemd service to apply config changes. The web UI will
          reconnect automatically when the service comes back up (~5 s).
        </p>
        <div v-if="restartOk" class="notice ok-notice">Service restarted. Reloading…</div>
        <div v-if="restartError" class="notice error-notice">{{ restartError }}</div>
        <div class="actions">
          <button type="button" class="secondary" :disabled="restarting" @click="restartService">
            {{ restarting ? 'restarting…' : 'restart service' }}
          </button>
          <span v-if="restarting" class="hint">waiting for service to come back…</span>
        </div>
      </section>

      <!-- Global save for the config-file-backed settings (General + System). -->
      <div
        v-show="settingsTab === 'general' || settingsTab === 'system'"
        class="actions save-actions"
      >
        <button type="submit" :disabled="saving || !writable || !isDirty || !isFormValid">
          {{ saving ? 'saving…' : 'save settings' }}
        </button>
        <span v-if="!writable" class="hint">config file is not writable</span>
        <span v-else-if="!isDirty" class="hint">no unsaved changes</span>
      </div>

    </form>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 1.2rem; }
.page-header { display: flex; flex-direction: column; gap: 0.2rem; }
h1 { margin: 0; }

.settings-tabs {
  display: flex;
  gap: 0.25rem;
  border-bottom: 1px solid var(--border);
  flex-wrap: wrap;
}
.settings-tabs button {
  appearance: none;
  background: transparent;
  border: none;
  border-bottom: 2px solid transparent;
  padding: 0.5rem 0.9rem;
  font: inherit;
  color: var(--muted);
  cursor: pointer;
  margin-bottom: -1px;
}
.settings-tabs button:hover { color: var(--fg); }
.settings-tabs button.active {
  color: var(--fg);
  border-bottom-color: var(--accent, #4a90d9);
  font-weight: 600;
}
.save-actions { position: sticky; bottom: 0; }
h2 { margin: 0 0 1rem; font-size: 1em; text-transform: uppercase; letter-spacing: 0.06em; color: var(--muted); }
.small { font-size: 0.85em; }
p { margin: 0; }

.notice {
  padding: 0.7rem 1rem;
  border-radius: 4px;
  font-size: 0.9em;
  display: flex;
  flex-direction: column;
  gap: 0.4rem;
}
.ok-notice    { border: 1px solid #2a8a2a; background: rgba(42,138,42,0.08); color: #2a8a2a; }
.warn-notice  { border: 1px solid var(--warning, #b88b00); background: color-mix(in srgb, var(--warning, #b88b00) 8%, transparent); }
.error-notice { border: 1px solid var(--error); background: rgba(200,60,60,0.08); color: var(--error); }

.notice pre {
  margin: 0.2rem 0;
  padding: 0.5rem 0.75rem;
  background: rgba(0,0,0,0.15);
  border-radius: 4px;
  font-size: 0.85em;
  white-space: pre-wrap;
  word-break: break-all;
}
.hint-block { color: inherit; opacity: 0.85; font-size: 0.85em; }

.settings-form { display: flex; flex-direction: column; gap: 1rem; }

.card {
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 1.1rem 1.2rem;
  background: var(--bg);
  display: flex;
  flex-direction: column;
  gap: 0.9rem;
}

.field { display: flex; flex-direction: column; gap: 0.3rem; }
.field label { font-size: 0.85em; font-weight: 600; }
.field input[type="text"],
.field input[type="number"],
.field textarea,
.field select {
  width: 100%;
  max-width: 420px;
  padding: 0.4rem 0.55rem;
  border: 1px solid var(--border);
  border-radius: 4px;
  background: var(--row-alt);
  color: var(--fg);
  font-size: 0.9em;
  font-family: inherit;
}
.field textarea { resize: vertical; }
.field select { cursor: pointer; }
.hint { font-size: 0.78em; color: var(--muted); margin: 0; }
.field-error { font-size: 0.78em; color: var(--error); margin: 0; }
.has-error input,
.has-error select,
.has-error textarea { border-color: var(--error); }

.checkbox-field label {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  font-size: 0.9em;
  font-weight: normal;
  cursor: pointer;
}

.field-row {
  display: flex;
  gap: 1.5rem;
  flex-wrap: wrap;
}
.field-row .field { flex: 1; min-width: 160px; }

.actions { display: flex; align-items: center; gap: 1rem; padding-top: 0.4rem; }

.key-display {
  display: flex;
  align-items: center;
  gap: 0.4rem;
  flex-wrap: wrap;
}
.key-hex {
  font-family: monospace;
  font-size: 0.82em;
  word-break: break-all;
  color: var(--fg);
}
.icon-btn {
  background: none;
  border: none;
  cursor: pointer;
  font-size: 1em;
  padding: 0.1rem 0.3rem;
  color: var(--muted);
}
.icon-btn:hover { color: var(--fg); }
</style>

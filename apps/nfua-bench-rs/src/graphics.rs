//! 3D Graphics (offscreen OpenGL shader render via GLX Pbuffer / EGL fallback)
//! and Desktop & Media (VA-API/NVDEC probe + 1080p tiny-skia 2D UI & media compositing).

use crate::{privacy, sysinfo};
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::{json, Map, Value};
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::hint::black_box;
use std::process::{Command, Stdio};
use std::time::Instant;

const SOFTWARE_TOKENS: &[&str] = &[
    "llvmpipe",
    "softpipe",
    "swrast",
    "swiftshader",
    "lavapipe",
    "mesa offscreen",
];

const VERT_SRC: &str = r#"#version 120
attribute vec2 a_pos;
varying vec2 v_uv;
void main() {
    v_uv = a_pos * 0.5 + 0.5;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
"#;

const FRAG_SRC: &str = r#"#version 120
varying vec2 v_uv;
uniform float u_time;

float map_scene(vec3 p, float t) {
    vec3 z = p;
    float dr = 1.0;
    float r = 0.0;
    float c_t = cos(t * 0.37);
    float s_t = sin(t * 0.37);
    mat2 rot = mat2(c_t, -s_t, s_t, c_t);
    for (int j = 0; j < 8; j++) {
        z.xz = rot * z.xz;
        z = abs(z) - vec3(0.45, 0.42, 0.48);
        if (z.x < z.y) z.xy = z.yx;
        if (z.x < z.z) z.xz = z.zx;
        if (z.y < z.z) z.yz = z.zy;
        z = z * 1.48 - vec3(0.32, 0.28, 0.30);
        dr *= 1.48;
        r = length(z);
    }
    return (r - 0.85) / dr;
}

vec3 calc_normal(vec3 p, float t) {
    vec2 e = vec2(0.0025, -0.0025);
    return normalize(
        e.xyy * map_scene(p + e.xyy, t) +
        e.yyx * map_scene(p + e.yyx, t) +
        e.yxy * map_scene(p + e.yxy, t) +
        e.xxx * map_scene(p + e.xxx, t)
    );
}

void main() {
    vec2 uv = v_uv * 2.0 - 1.0;
    uv.x *= 1.7777778;
    float t = u_time;

    vec3 ro = vec3(1.85 * sin(t * 0.25), 0.55 * cos(t * 0.31), 1.85 * cos(t * 0.25));
    vec3 ta = vec3(0.0, 0.0, 0.0);
    vec3 ww = normalize(ta - ro);
    vec3 uu = normalize(cross(ww, vec3(0.0, 1.0, 0.0)));
    vec3 vv = cross(uu, ww);
    vec3 rd = normalize(uv.x * uu + uv.y * vv + 1.55 * ww);

    float dist = 0.0;
    float glow = 0.0;
    float min_d = 100.0;
    for (int i = 0; i < 96; i++) {
        vec3 pos = ro + rd * dist;
        float d = map_scene(pos, t);
        min_d = min(min_d, abs(d));
        glow += exp(-3.2 * abs(d)) * 0.024;
        dist += max(0.010, abs(d) * 0.55);
    }

    vec3 hit = ro + rd * min(dist, 4.5);
    vec3 n = calc_normal(hit, t);
    vec3 light_dir = normalize(vec3(0.65, 0.82, 0.48));
    vec3 view_dir = -rd;
    vec3 half_v = normalize(light_dir + view_dir);
    float diff = max(dot(n, light_dir), 0.0);
    float spec = pow(max(dot(n, half_v), 0.0), 48.0);
    float fres = pow(1.0 - max(dot(n, view_dir), 0.0), 3.0);

    vec2 z = uv * 0.72 + vec2(0.08 * sin(t), 0.08 * cos(t * 0.8));
    vec2 c = vec2(-0.745 + 0.06 * cos(t * 0.5), 0.186 + 0.06 * sin(t * 0.6));
    float f_acc = 0.0;
    float amp = 0.5;
    for (int k = 0; k < 192; k++) {
        z = vec2(z.x * z.x - z.y * z.y, 2.0 * z.x * z.y) + c;
        float m2 = dot(z, z);
        f_acc += amp * exp(-0.42 * m2) * (0.5 + 0.5 * sin(m2 * 1.7 + float(k) * 0.15));
        z = clamp(z, -3.5, 3.5);
        amp *= 0.985;
    }

    vec3 base_col = mix(vec3(0.05, 0.12, 0.28), vec3(0.08, 0.68, 0.96), clamp(f_acc * 0.22, 0.0, 1.0));
    vec3 rim_col = vec3(0.22, 0.95, 0.69);
    vec3 col = base_col * (0.25 + 0.75 * diff)
             + vec3(0.95, 0.98, 1.0) * spec * 0.85
             + rim_col * (fres * 0.45 + glow * 0.55)
             + vec3(0.03, 0.06, 0.12) * exp(-min_d * 4.0);
    col = col / (1.0 + col * 0.35);
    gl_FragColor = vec4(clamp(col, 0.0, 1.0), 1.0);
}
"#;

pub fn is_software_renderer(renderer_str: &str) -> bool {
    let low = renderer_str.to_ascii_lowercase();
    SOFTWARE_TOKENS.iter().any(|tok| low.contains(tok))
}

fn round_dec(x: f64, p: i32) -> f64 {
    let f = 10f64.powi(p);
    (x * f).round() / f
}

fn fallback_3d(
    reason: &str,
    width: i32,
    height: i32,
    elapsed_ms: f64,
    renderer: Option<&str>,
    sw: bool,
) -> Map<String, Value> {
    let rend = {
        let s = privacy::sanitize_text(renderer.unwrap_or("Offscreen (No GL)"), &[]);
        if s.is_empty() {
            "Offscreen".to_string()
        } else {
            s
        }
    };
    let mut m = Map::new();
    m.insert("gl_available".into(), json!(false));
    m.insert("software_renderer".into(), json!(sw));
    m.insert("renderer".into(), json!(rend));
    m.insert("vendor".into(), json!("None"));
    m.insert("gl_version".into(), json!(""));
    m.insert("resolution".into(), json!(format!("{width}x{height}")));
    m.insert("frames".into(), json!(0));
    m.insert("fps".into(), json!(0.0));
    m.insert("mpix_s".into(), json!(0.0));
    m.insert("note".into(), json!(privacy::sanitize_text(reason, &[])));
    m.insert("elapsed_ms".into(), json!(round_dec(elapsed_ms, 2)));
    m
}

pub fn probe_vulkan_renderer(quick: bool) -> Option<String> {
    if quick || env::var("DISPLAY").map(|v| v.is_empty()).unwrap_or(true) {
        return None;
    }
    let out = Command::new("vulkaninfo")
        .arg("--summary")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        if line.contains("deviceName") {
            if let Some((_, rhs)) = line.split_once('=') {
                let name = rhs.trim();
                if !name.is_empty() && !is_software_renderer(name) {
                    let clean = privacy::sanitize_text(name, &[]);
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Dynamic OpenGL + GLX / EGL offscreen benchmark (zero extra Cargo deps)
// ---------------------------------------------------------------------------

type GlEnum = u32;
type GlUint = u32;
type GlInt = i32;
type GlSizei = i32;
type GlFloat = f32;
type GlChar = libc::c_char;

struct GlProcs {
    get_string: unsafe extern "C" fn(GlEnum) -> *const u8,
    viewport: unsafe extern "C" fn(GlInt, GlInt, GlSizei, GlSizei),
    finish: unsafe extern "C" fn(),
    draw_arrays: unsafe extern "C" fn(GlEnum, GlInt, GlSizei),
    create_shader: unsafe extern "C" fn(GlEnum) -> GlUint,
    shader_source: unsafe extern "C" fn(GlUint, GlSizei, *const *const GlChar, *const GlInt),
    compile_shader: unsafe extern "C" fn(GlUint),
    get_shaderiv: unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt),
    delete_shader: unsafe extern "C" fn(GlUint),
    create_program: unsafe extern "C" fn() -> GlUint,
    attach_shader: unsafe extern "C" fn(GlUint, GlUint),
    link_program: unsafe extern "C" fn(GlUint),
    get_programiv: unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt),
    use_program: unsafe extern "C" fn(GlUint),
    delete_program: unsafe extern "C" fn(GlUint),
    get_attrib_location: unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt,
    get_uniform_location: unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt,
    uniform1f: unsafe extern "C" fn(GlInt, GlFloat),
    enable_vertex_attrib_array: unsafe extern "C" fn(GlUint),
    disable_vertex_attrib_array: unsafe extern "C" fn(GlUint),
    vertex_attrib_pointer:
        unsafe extern "C" fn(GlUint, GlInt, GlEnum, u8, GlSizei, *const libc::c_void),
    gen_buffers: unsafe extern "C" fn(GlSizei, *mut GlUint),
    bind_buffer: unsafe extern "C" fn(GlEnum, GlUint),
    buffer_data: unsafe extern "C" fn(GlEnum, isize, *const libc::c_void, GlEnum),
    delete_buffers: unsafe extern "C" fn(GlSizei, *const GlUint),
    gen_framebuffers: unsafe extern "C" fn(GlSizei, *mut GlUint),
    bind_framebuffer: unsafe extern "C" fn(GlEnum, GlUint),
    delete_framebuffers: unsafe extern "C" fn(GlSizei, *const GlUint),
    gen_renderbuffers: unsafe extern "C" fn(GlSizei, *mut GlUint),
    bind_renderbuffer: unsafe extern "C" fn(GlEnum, GlUint),
    renderbuffer_storage: unsafe extern "C" fn(GlEnum, GlEnum, GlSizei, GlSizei),
    framebuffer_renderbuffer: unsafe extern "C" fn(GlEnum, GlEnum, GlEnum, GlUint),
    check_framebuffer_status: unsafe extern "C" fn(GlEnum) -> GlEnum,
    delete_renderbuffers: unsafe extern "C" fn(GlSizei, *const GlUint),
}

impl GlProcs {
    unsafe fn load<F>(mut get_proc: F) -> Option<Self>
    where
        F: FnMut(&CStr) -> *const libc::c_void,
    {
        macro_rules! proc_fn {
            ($name:literal, $ty:ty) => {{
                let p = get_proc($name);
                if p.is_null() {
                    return None;
                }
                std::mem::transmute::<*const libc::c_void, $ty>(p)
            }};
        }
        Some(Self {
            get_string: proc_fn!(c"glGetString", unsafe extern "C" fn(GlEnum) -> *const u8),
            viewport: proc_fn!(c"glViewport", unsafe extern "C" fn(GlInt, GlInt, GlSizei, GlSizei)),
            finish: proc_fn!(c"glFinish", unsafe extern "C" fn()),
            draw_arrays: proc_fn!(c"glDrawArrays", unsafe extern "C" fn(GlEnum, GlInt, GlSizei)),
            create_shader: proc_fn!(c"glCreateShader", unsafe extern "C" fn(GlEnum) -> GlUint),
            shader_source: proc_fn!(
                c"glShaderSource",
                unsafe extern "C" fn(GlUint, GlSizei, *const *const GlChar, *const GlInt)
            ),
            compile_shader: proc_fn!(c"glCompileShader", unsafe extern "C" fn(GlUint)),
            get_shaderiv: proc_fn!(
                c"glGetShaderiv",
                unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt)
            ),
            delete_shader: proc_fn!(c"glDeleteShader", unsafe extern "C" fn(GlUint)),
            create_program: proc_fn!(c"glCreateProgram", unsafe extern "C" fn() -> GlUint),
            attach_shader: proc_fn!(c"glAttachShader", unsafe extern "C" fn(GlUint, GlUint)),
            link_program: proc_fn!(c"glLinkProgram", unsafe extern "C" fn(GlUint)),
            get_programiv: proc_fn!(
                c"glGetProgramiv",
                unsafe extern "C" fn(GlUint, GlEnum, *mut GlInt)
            ),
            use_program: proc_fn!(c"glUseProgram", unsafe extern "C" fn(GlUint)),
            delete_program: proc_fn!(c"glDeleteProgram", unsafe extern "C" fn(GlUint)),
            get_attrib_location: proc_fn!(
                c"glGetAttribLocation",
                unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt
            ),
            get_uniform_location: proc_fn!(
                c"glGetUniformLocation",
                unsafe extern "C" fn(GlUint, *const GlChar) -> GlInt
            ),
            uniform1f: proc_fn!(c"glUniform1f", unsafe extern "C" fn(GlInt, GlFloat)),
            enable_vertex_attrib_array: proc_fn!(
                c"glEnableVertexAttribArray",
                unsafe extern "C" fn(GlUint)
            ),
            disable_vertex_attrib_array: proc_fn!(
                c"glDisableVertexAttribArray",
                unsafe extern "C" fn(GlUint)
            ),
            vertex_attrib_pointer: proc_fn!(
                c"glVertexAttribPointer",
                unsafe extern "C" fn(GlUint, GlInt, GlEnum, u8, GlSizei, *const libc::c_void)
            ),
            gen_buffers: proc_fn!(c"glGenBuffers", unsafe extern "C" fn(GlSizei, *mut GlUint)),
            bind_buffer: proc_fn!(c"glBindBuffer", unsafe extern "C" fn(GlEnum, GlUint)),
            buffer_data: proc_fn!(
                c"glBufferData",
                unsafe extern "C" fn(GlEnum, isize, *const libc::c_void, GlEnum)
            ),
            delete_buffers: proc_fn!(
                c"glDeleteBuffers",
                unsafe extern "C" fn(GlSizei, *const GlUint)
            ),
            gen_framebuffers: proc_fn!(
                c"glGenFramebuffers",
                unsafe extern "C" fn(GlSizei, *mut GlUint)
            ),
            bind_framebuffer: proc_fn!(c"glBindFramebuffer", unsafe extern "C" fn(GlEnum, GlUint)),
            delete_framebuffers: proc_fn!(
                c"glDeleteFramebuffers",
                unsafe extern "C" fn(GlSizei, *const GlUint)
            ),
            gen_renderbuffers: proc_fn!(
                c"glGenRenderbuffers",
                unsafe extern "C" fn(GlSizei, *mut GlUint)
            ),
            bind_renderbuffer: proc_fn!(
                c"glBindRenderbuffer",
                unsafe extern "C" fn(GlEnum, GlUint)
            ),
            renderbuffer_storage: proc_fn!(
                c"glRenderbufferStorage",
                unsafe extern "C" fn(GlEnum, GlEnum, GlSizei, GlSizei)
            ),
            framebuffer_renderbuffer: proc_fn!(
                c"glFramebufferRenderbuffer",
                unsafe extern "C" fn(GlEnum, GlEnum, GlEnum, GlUint)
            ),
            check_framebuffer_status: proc_fn!(
                c"glCheckFramebufferStatus",
                unsafe extern "C" fn(GlEnum) -> GlEnum
            ),
            delete_renderbuffers: proc_fn!(
                c"glDeleteRenderbuffers",
                unsafe extern "C" fn(GlSizei, *const GlUint)
            ),
        })
    }
}

unsafe fn execute_shader_bench(
    gl: &GlProcs,
    width: i32,
    height: i32,
    quick: bool,
    t0: Instant,
) -> Result<Map<String, Value>, (String, Option<String>, bool)> {
    const GL_VENDOR: u32 = 0x1F00;
    const GL_RENDERER: u32 = 0x1F01;
    const GL_VERSION: u32 = 0x1F02;
    const GL_TRIANGLES: u32 = 0x0004;
    const GL_FLOAT: u32 = 0x1406;
    const GL_ARRAY_BUFFER: u32 = 0x8892;
    const GL_STATIC_DRAW: u32 = 0x88E4;
    const GL_FRAGMENT_SHADER: u32 = 0x8B30;
    const GL_VERTEX_SHADER: u32 = 0x8B31;
    const GL_COMPILE_STATUS: u32 = 0x8B81;
    const GL_LINK_STATUS: u32 = 0x8B82;
    const GL_FRAMEBUFFER: u32 = 0x8D40;
    const GL_RENDERBUFFER: u32 = 0x8D41;
    const GL_RGBA8: u32 = 0x8058;
    const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
    const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;

    let read_gl_str = |e: u32, def: &str| -> String {
        let p = (gl.get_string)(e);
        if p.is_null() {
            def.to_string()
        } else {
            CStr::from_ptr(p.cast()).to_string_lossy().into_owned()
        }
    };
    let renderer = read_gl_str(GL_RENDERER, "Unknown OpenGL");
    let vendor = read_gl_str(GL_VENDOR, "Unknown");
    let gl_version = read_gl_str(GL_VERSION, "");
    let sw = is_software_renderer(&renderer) || is_software_renderer(&vendor);

    // Offscreen FBO + RGBA8 Renderbuffer
    let mut fbo: GlUint = 0;
    let mut rbo: GlUint = 0;
    (gl.gen_framebuffers)(1, &mut fbo);
    (gl.bind_framebuffer)(GL_FRAMEBUFFER, fbo);
    (gl.gen_renderbuffers)(1, &mut rbo);
    (gl.bind_renderbuffer)(GL_RENDERBUFFER, rbo);
    (gl.renderbuffer_storage)(GL_RENDERBUFFER, GL_RGBA8, width, height);
    (gl.framebuffer_renderbuffer)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, rbo);
    if (gl.check_framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
        (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        (gl.delete_renderbuffers)(1, &rbo);
        (gl.delete_framebuffers)(1, &fbo);
        return Err(("FBO incomplete".into(), Some(renderer), sw));
    }

    let compile = |kind: u32, src: &str| -> Option<GlUint> {
        let sh = (gl.create_shader)(kind);
        let csrc = CString::new(src).ok()?;
        let ptr = csrc.as_ptr();
        (gl.shader_source)(sh, 1, &ptr, std::ptr::null());
        (gl.compile_shader)(sh);
        let mut ok: GlInt = 0;
        (gl.get_shaderiv)(sh, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            (gl.delete_shader)(sh);
            return None;
        }
        Some(sh)
    };

    let Some(vs) = compile(GL_VERTEX_SHADER, VERT_SRC) else {
        (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        (gl.delete_renderbuffers)(1, &rbo);
        (gl.delete_framebuffers)(1, &fbo);
        return Err(("vertex shader compile failed".into(), Some(renderer), sw));
    };
    let Some(fs) = compile(GL_FRAGMENT_SHADER, FRAG_SRC) else {
        (gl.delete_shader)(vs);
        (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        (gl.delete_renderbuffers)(1, &rbo);
        (gl.delete_framebuffers)(1, &fbo);
        return Err(("fragment shader compile failed".into(), Some(renderer), sw));
    };
    let prog = (gl.create_program)();
    (gl.attach_shader)(prog, vs);
    (gl.attach_shader)(prog, fs);
    (gl.link_program)(prog);
    (gl.delete_shader)(vs);
    (gl.delete_shader)(fs);
    let mut linked: GlInt = 0;
    (gl.get_programiv)(prog, GL_LINK_STATUS, &mut linked);
    if linked == 0 {
        (gl.delete_program)(prog);
        (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        (gl.delete_renderbuffers)(1, &rbo);
        (gl.delete_framebuffers)(1, &fbo);
        return Err(("shader program link failed".into(), Some(renderer), sw));
    }

    let verts: [f32; 12] = [
        -1.0, -1.0, 1.0, -1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0, 1.0, 1.0,
    ];
    let mut vbo: GlUint = 0;
    (gl.gen_buffers)(1, &mut vbo);
    (gl.bind_buffer)(GL_ARRAY_BUFFER, vbo);
    (gl.buffer_data)(
        GL_ARRAY_BUFFER,
        std::mem::size_of_val(&verts) as isize,
        verts.as_ptr().cast(),
        GL_STATIC_DRAW,
    );

    let pos_loc = (gl.get_attrib_location)(prog, c"a_pos".as_ptr());
    let time_loc = (gl.get_uniform_location)(prog, c"u_time".as_ptr());

    (gl.viewport)(0, 0, width, height);
    (gl.use_program)(prog);
    if pos_loc >= 0 {
        (gl.enable_vertex_attrib_array)(pos_loc as GlUint);
        (gl.vertex_attrib_pointer)(pos_loc as GlUint, 2, GL_FLOAT, 0, 0, std::ptr::null());
    }

    // Warmup pass
    let warm_t0 = Instant::now();
    let warm_min = if quick { 2 } else { 8 };
    let warm_sec = if quick { 0.05 } else { 0.20 };
    let warm_cap = if quick { 0.15 } else { 0.45 };
    let mut wi = 0;
    while wi < warm_min || warm_t0.elapsed().as_secs_f64() < warm_sec {
        (gl.uniform1f)(time_loc, 0.05 * (wi + 1) as f32);
        (gl.draw_arrays)(GL_TRIANGLES, 0, 6);
        (gl.finish)();
        wi += 1;
        if warm_t0.elapsed().as_secs_f64() >= warm_cap {
            break;
        }
    }

    // Batched fixed-duration timed workload (1.25s Full, 0.25s Quick)
    let target_sec = if quick { 0.25 } else { 1.25 };
    let batch_size = if sw { 1 } else if quick { 2 } else { 4 };
    let min_frames = if sw { 1 } else if quick { 4 } else { 8 };
    let max_sec = if quick { 0.45 } else { 2.0 };

    let t_render = Instant::now();
    let mut done: i32 = 0;
    loop {
        for _ in 0..batch_size {
            done += 1;
            (gl.uniform1f)(time_loc, 0.05 * done as f32);
            (gl.draw_arrays)(GL_TRIANGLES, 0, 6);
        }
        (gl.finish)();
        let el = t_render.elapsed().as_secs_f64();
        if (el >= target_sec && done >= min_frames) || el >= max_sec {
            break;
        }
    }
    let dt = t_render.elapsed().as_secs_f64().max(1e-6);
    let fps = (done as f64) / dt;
    let mpix_s = (fps * (width as f64) * (height as f64)) / 1e6;

    if pos_loc >= 0 {
        (gl.disable_vertex_attrib_array)(pos_loc as GlUint);
    }
    (gl.use_program)(0);
    (gl.bind_buffer)(GL_ARRAY_BUFFER, 0);
    (gl.delete_buffers)(1, &vbo);
    (gl.delete_program)(prog);
    (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
    (gl.delete_renderbuffers)(1, &rbo);
    (gl.delete_framebuffers)(1, &fbo);

    let vk_name = if sw {
        None
    } else {
        probe_vulkan_renderer(quick)
    };
    let clean_r = {
        let s = privacy::sanitize_text(&renderer, &[]);
        if s.is_empty() { "OpenGL".to_string() } else { s }
    };
    let clean_v = {
        let s = privacy::sanitize_text(&vendor, &[]);
        if s.is_empty() { "Unknown".to_string() } else { s }
    };

    let mut m = Map::new();
    m.insert("gl_available".into(), json!(true));
    m.insert("software_renderer".into(), json!(sw));
    m.insert("renderer".into(), json!(clean_r));
    m.insert("vendor".into(), json!(clean_v));
    m.insert("gl_version".into(), json!(privacy::sanitize_text(&gl_version, &[])));
    m.insert("vulkan_renderer".into(), json!(vk_name));
    m.insert("resolution".into(), json!(format!("{width}x{height}")));
    m.insert("frames".into(), json!(done));
    m.insert("fps".into(), json!(round_dec(fps, 2)));
    m.insert("mpix_s".into(), json!(round_dec(mpix_s, 2)));
    m.insert(
        "elapsed_ms".into(),
        json!(round_dec(t0.elapsed().as_secs_f64() * 1000.0, 2)),
    );
    Ok(m)
}

fn try_glx_bench(width: i32, height: i32, quick: bool, t0: Instant) -> Result<Map<String, Value>, String> {
    if env::var("DISPLAY").map(|v| v.is_empty()).unwrap_or(true) {
        return Err("no DISPLAY for GLX".into());
    }
    unsafe {
        let x11 = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
        let gl_lib = libc::dlopen(c"libGL.so.1".as_ptr(), libc::RTLD_LAZY);
        if x11.is_null() || gl_lib.is_null() {
            if !x11.is_null() { libc::dlclose(x11); }
            if !gl_lib.is_null() { libc::dlclose(gl_lib); }
            return Err("libX11/libGL unavailable".into());
        }

        type OpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
        type CloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type DefaultScreenFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XFreeFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type ChooseFbFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_int,
            *const libc::c_int,
            *mut libc::c_int,
        ) -> *mut *mut libc::c_void;
        type CreatePbufFn = unsafe extern "C" fn(
            *mut libc::c_void,
            *mut libc::c_void,
            *const libc::c_int,
        ) -> libc::c_ulong;
        type DestroyPbufFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong);
        type CreateCtxFn = unsafe extern "C" fn(
            *mut libc::c_void,
            *mut libc::c_void,
            libc::c_int,
            *mut libc::c_void,
            libc::c_int,
        ) -> *mut libc::c_void;
        type DestroyCtxFn = unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void);
        type MakeCurFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_ulong,
            *mut libc::c_void,
        ) -> libc::c_int;
        type GetProcFn = unsafe extern "C" fn(*const u8) -> *const libc::c_void;

        macro_rules! sym {
            ($lib:expr, $name:literal, $ty:ty) => {{
                let p = libc::dlsym($lib, $name.as_ptr());
                if p.is_null() {
                    libc::dlclose(gl_lib);
                    libc::dlclose(x11);
                    return Err(format!("missing symbol {}", $name.to_string_lossy()));
                }
                std::mem::transmute::<*mut libc::c_void, $ty>(p)
            }};
        }

        let x_open: OpenDisplayFn = sym!(x11, c"XOpenDisplay", OpenDisplayFn);
        let x_close: CloseDisplayFn = sym!(x11, c"XCloseDisplay", CloseDisplayFn);
        let x_def_scr: DefaultScreenFn = sym!(x11, c"XDefaultScreen", DefaultScreenFn);
        let x_free: XFreeFn = sym!(x11, c"XFree", XFreeFn);
        let glx_choose: ChooseFbFn = sym!(gl_lib, c"glXChooseFBConfig", ChooseFbFn);
        let glx_create_pbuf: CreatePbufFn = sym!(gl_lib, c"glXCreatePbuffer", CreatePbufFn);
        let glx_destroy_pbuf: DestroyPbufFn = sym!(gl_lib, c"glXDestroyPbuffer", DestroyPbufFn);
        let glx_create_ctx: CreateCtxFn = sym!(gl_lib, c"glXCreateNewContext", CreateCtxFn);
        let glx_destroy_ctx: DestroyCtxFn = sym!(gl_lib, c"glXDestroyContext", DestroyCtxFn);
        let glx_make_cur: MakeCurFn = sym!(gl_lib, c"glXMakeContextCurrent", MakeCurFn);
        let glx_get_proc: GetProcFn = sym!(gl_lib, c"glXGetProcAddressARB", GetProcFn);

        let dpy = x_open(std::ptr::null());
        if dpy.is_null() {
            libc::dlclose(gl_lib);
            libc::dlclose(x11);
            return Err("XOpenDisplay failed".into());
        }
        let scr = x_def_scr(dpy);
        // GLX_DRAWABLE_TYPE=0x8010, GLX_PBUFFER_BIT=0x0004, GLX_RENDER_TYPE=0x8011, GLX_RGBA_BIT=0x0001
        let fb_attrs: [libc::c_int; 5] = [0x8010, 0x0004, 0x8011, 0x0001, 0];
        let mut n_cfg: libc::c_int = 0;
        let cfgs = glx_choose(dpy, scr, fb_attrs.as_ptr(), &mut n_cfg);
        if cfgs.is_null() || n_cfg <= 0 {
            x_close(dpy);
            libc::dlclose(gl_lib);
            libc::dlclose(x11);
            return Err("no GLX Pbuffer FBConfig".into());
        }
        let cfg = *cfgs;
        x_free(cfgs.cast());

        // GLX_PBUFFER_WIDTH=0x8041, GLX_PBUFFER_HEIGHT=0x8040 (small 16x16 backing; we render into FBO)
        let pb_attrs: [libc::c_int; 5] = [0x8041, 16, 0x8040, 16, 0];
        let pbuf = glx_create_pbuf(dpy, cfg, pb_attrs.as_ptr());
        // GLX_RGBA_TYPE=0x8014
        let ctx = glx_create_ctx(dpy, cfg, 0x8014, std::ptr::null_mut(), 1);
        if pbuf == 0 || ctx.is_null() || glx_make_cur(dpy, pbuf, pbuf, ctx) == 0 {
            if !ctx.is_null() { glx_destroy_ctx(dpy, ctx); }
            if pbuf != 0 { glx_destroy_pbuf(dpy, pbuf); }
            x_close(dpy);
            libc::dlclose(gl_lib);
            libc::dlclose(x11);
            return Err("GLX context activation failed".into());
        }

        let res = match GlProcs::load(|name| {
            let p = glx_get_proc(name.as_ptr().cast());
            if !p.is_null() { p } else { libc::dlsym(gl_lib, name.as_ptr()).cast() }
        }) {
            Some(procs) => execute_shader_bench(&procs, width, height, quick, t0).map_err(|(e, _, _)| e),
            None => Err("OpenGL 2.0 functions unavailable".into()),
        };

        glx_make_cur(dpy, 0, 0, std::ptr::null_mut());
        glx_destroy_ctx(dpy, ctx);
        glx_destroy_pbuf(dpy, pbuf);
        x_close(dpy);
        libc::dlclose(gl_lib);
        libc::dlclose(x11);
        res
    }
}

fn try_egl_bench(width: i32, height: i32, quick: bool, t0: Instant) -> Result<Map<String, Value>, String> {
    unsafe {
        let egl = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_LAZY);
        let gl_lib = libc::dlopen(c"libGL.so.1".as_ptr(), libc::RTLD_LAZY);
        if egl.is_null() || gl_lib.is_null() {
            if !egl.is_null() { libc::dlclose(egl); }
            if !gl_lib.is_null() { libc::dlclose(gl_lib); }
            return Err("libEGL/libGL unavailable".into());
        }

        type GetDpyFn = unsafe extern "C" fn(*mut libc::c_void) -> *mut libc::c_void;
        type InitFn = unsafe extern "C" fn(*mut libc::c_void, *mut i32, *mut i32) -> u32;
        type TermFn = unsafe extern "C" fn(*mut libc::c_void) -> u32;
        type BindApiFn = unsafe extern "C" fn(u32) -> u32;
        type ChooseCfgFn = unsafe extern "C" fn(
            *mut libc::c_void,
            *const i32,
            *mut *mut libc::c_void,
            i32,
            *mut i32,
        ) -> u32;
        type CreatePbufFn =
            unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *const i32) -> *mut libc::c_void;
        type DestroySurfFn = unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> u32;
        type CreateCtxFn = unsafe extern "C" fn(
            *mut libc::c_void,
            *mut libc::c_void,
            *mut libc::c_void,
            *const i32,
        ) -> *mut libc::c_void;
        type DestroyCtxFn = unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> u32;
        type MakeCurFn = unsafe extern "C" fn(
            *mut libc::c_void,
            *mut libc::c_void,
            *mut libc::c_void,
            *mut libc::c_void,
        ) -> u32;
        type GetProcFn = unsafe extern "C" fn(*const libc::c_char) -> *const libc::c_void;

        macro_rules! sym {
            ($lib:expr, $name:literal, $ty:ty) => {{
                let p = libc::dlsym($lib, $name.as_ptr());
                if p.is_null() {
                    libc::dlclose(gl_lib);
                    libc::dlclose(egl);
                    return Err(format!("missing EGL symbol {}", $name.to_string_lossy()));
                }
                std::mem::transmute::<*mut libc::c_void, $ty>(p)
            }};
        }

        let egl_get_dpy: GetDpyFn = sym!(egl, c"eglGetDisplay", GetDpyFn);
        let egl_init: InitFn = sym!(egl, c"eglInitialize", InitFn);
        let egl_term: TermFn = sym!(egl, c"eglTerminate", TermFn);
        let egl_bind_api: BindApiFn = sym!(egl, c"eglBindAPI", BindApiFn);
        let egl_choose: ChooseCfgFn = sym!(egl, c"eglChooseConfig", ChooseCfgFn);
        let egl_create_pbuf: CreatePbufFn = sym!(egl, c"eglCreatePbufferSurface", CreatePbufFn);
        let egl_destroy_surf: DestroySurfFn = sym!(egl, c"eglDestroySurface", DestroySurfFn);
        let egl_create_ctx: CreateCtxFn = sym!(egl, c"eglCreateContext", CreateCtxFn);
        let egl_destroy_ctx: DestroyCtxFn = sym!(egl, c"eglDestroyContext", DestroyCtxFn);
        let egl_make_cur: MakeCurFn = sym!(egl, c"eglMakeCurrent", MakeCurFn);
        let egl_get_proc: GetProcFn = sym!(egl, c"eglGetProcAddress", GetProcFn);

        let dpy = egl_get_dpy(std::ptr::null_mut());
        if dpy.is_null() || egl_init(dpy, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
            libc::dlclose(gl_lib);
            libc::dlclose(egl);
            return Err("eglInitialize failed".into());
        }
        // EGL_OPENGL_API = 0x30A2
        if egl_bind_api(0x30A2) == 0 {
            egl_term(dpy);
            libc::dlclose(gl_lib);
            libc::dlclose(egl);
            return Err("eglBindAPI(OPENGL) failed".into());
        }
        // EGL_SURFACE_TYPE=0x3033, EGL_PBUFFER_BIT=0x0001, EGL_RENDERABLE_TYPE=0x3040, EGL_OPENGL_BIT=0x0008, EGL_NONE=0x3038
        let cfg_attrs: [i32; 5] = [0x3033, 0x0001, 0x3040, 0x0008, 0x3038];
        let mut cfg: *mut libc::c_void = std::ptr::null_mut();
        let mut n_cfg: i32 = 0;
        if egl_choose(dpy, cfg_attrs.as_ptr(), &mut cfg, 1, &mut n_cfg) == 0 || n_cfg <= 0 {
            egl_term(dpy);
            libc::dlclose(gl_lib);
            libc::dlclose(egl);
            return Err("no EGL OpenGL Pbuffer config".into());
        }
        // EGL_WIDTH=0x3057, EGL_HEIGHT=0x3056
        let pb_attrs: [i32; 5] = [0x3057, 16, 0x3056, 16, 0x3038];
        let surf = egl_create_pbuf(dpy, cfg, pb_attrs.as_ptr());
        let ctx_attrs: [i32; 1] = [0x3038];
        let ctx = egl_create_ctx(dpy, cfg, std::ptr::null_mut(), ctx_attrs.as_ptr());
        if surf.is_null() || ctx.is_null() || egl_make_cur(dpy, surf, surf, ctx) == 0 {
            if !ctx.is_null() { egl_destroy_ctx(dpy, ctx); }
            if !surf.is_null() { egl_destroy_surf(dpy, surf); }
            egl_term(dpy);
            libc::dlclose(gl_lib);
            libc::dlclose(egl);
            return Err("EGL context activation failed".into());
        }

        let res = match GlProcs::load(|name| {
            let p = egl_get_proc(name.as_ptr());
            if !p.is_null() { p } else { libc::dlsym(gl_lib, name.as_ptr()).cast() }
        }) {
            Some(procs) => execute_shader_bench(&procs, width, height, quick, t0).map_err(|(e, _, _)| e),
            None => Err("OpenGL 2.0 functions unavailable".into()),
        };

        egl_make_cur(dpy, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        egl_destroy_ctx(dpy, ctx);
        egl_destroy_surf(dpy, surf);
        egl_term(dpy);
        libc::dlclose(gl_lib);
        libc::dlclose(egl);
        res
    }
}

pub fn run_graphics_3d(quick: bool) -> Map<String, Value> {
    let (width, height) = if quick { (960, 540) } else { (1920, 1080) };
    let t0 = Instant::now();

    if let Ok(m) = try_glx_bench(width, height, quick, t0) {
        return m;
    }
    match try_egl_bench(width, height, quick, t0) {
        Ok(m) => m,
        Err(reason) => fallback_3d(&reason, width, height, t0.elapsed().as_secs_f64() * 1000.0, None, true),
    }
}

pub fn probe_vaapi() -> (bool, Vec<String>, usize, String) {
    let cards = sysinfo::drm_cards();
    let has_nv = cards
        .iter()
        .any(|c| c.vendor.eq_ignore_ascii_case("0x10de") || c.driver == "nvidia");
    let vaapi_drivers = ["i915", "xe", "amdgpu", "radeon", "nouveau"];
    let vaapi_cards: Vec<&sysinfo::DrmCard> = cards
        .iter()
        .filter(|c| vaapi_drivers.contains(&c.driver.as_str()))
        .collect();

    let mut render_nodes: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(sysinfo::sysroot_path("/dev/dri")) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("renderD") {
                render_nodes.push(n);
            }
        }
    }
    render_nodes.sort();

    let mut profiles: Vec<String> = Vec::new();
    if !render_nodes.is_empty() && env::var("DISPLAY").map(|v| !v.is_empty()).unwrap_or(false) {
        if let Ok(out) = Command::new("vainfo")
            .args([
                "--display",
                "drm",
                "--device",
                &format!("/dev/dri/{}", render_nodes[0]),
            ])
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    if line.contains("VAProfile") && line.contains("VAEntrypointVLD") {
                        if let Some(first) = line.split_whitespace().next() {
                            let prof = first.replace("VAProfile", "").trim_end_matches(':').to_string();
                            if !prof.is_empty() && !profiles.contains(&prof) {
                                profiles.push(prof);
                            }
                        }
                    }
                }
            }
        }
    }

    let available = !profiles.is_empty() || (!vaapi_cards.is_empty() && !render_nodes.is_empty()) || has_nv;
    let summary = if !profiles.is_empty() {
        let top: Vec<&str> = profiles.iter().take(4).map(String::as_str).collect();
        format!("VA-API ({})", top.join(", "))
    } else if has_nv {
        "NVDEC / VA-API Bridge".to_string()
    } else if !vaapi_cards.is_empty() && !render_nodes.is_empty() {
        format!("VA-API ({})", vaapi_cards[0].driver)
    } else {
        "Software Decode Only".to_string()
    };
    profiles.truncate(8);
    (available, profiles, render_nodes.len(), summary)
}

pub fn run_desktop_media(quick: bool) -> Map<String, Value> {
    let (va_avail, profiles, _nodes, hw_dec) = probe_vaapi();
    let (w, h): (usize, usize) = if quick { (960, 540) } else { (1920, 1080) };
    let target_sec = if quick { 0.15 } else { 1.0 };
    let min_frames = if quick { 4 } else { 10 };
    let max_sec = if quick { 0.40 } else { 1.8 };

    // Direct BGRA32 framebuffer compositing matching Qt QImage/QPainter 2D UI & media workload
    let mut canvas = vec![0u32; w * h];
    let vw = w / 2;
    let vh = h / 2;
    let mut video_frame = vec![0u32; vw * vh];

    // Seed deterministic linear gradient (#0d6efd -> #20c997) in simulated decoded media frame
    for y in 0..vh {
        let fy = y as f32 / vh.max(1) as f32;
        for x in 0..vw {
            let fx = x as f32 / vw.max(1) as f32;
            let t = (fx + fy) * 0.5;
            let r = (0x0d as f32 + (0x20 - 0x0d) as f32 * t) as u32;
            let g = (0x6e as f32 + (0xc9 - 0x6e) as f32 * t) as u32;
            let b = (0xfd as f32 + (0x97 as f32 - 0xfd as f32) * t) as u32;
            video_frame[y * vw + x] = 0xff00_0000 | (r << 16) | (g << 8) | b;
        }
    }

    let bg_pixel: u32 = 0xff12_161f;
    let dst_vx = (w as f32 * 0.04) as usize;
    let dst_vy = (h as f32 * 0.08) as usize;
    let dst_vw = (w as f32 * 0.60) as usize;
    let dst_vh = (h as f32 * 0.60) as usize;
    let x_map: Vec<usize> = (0..dst_vw).map(|dx| (dx * vw) / dst_vw.max(1)).collect();
    let y_map: Vec<usize> = (0..dst_vh).map(|dy| (dy * vh) / dst_vh.max(1)).collect();

    let card_x = (w as f32 * 0.67) as usize;
    let card_w = (w as f32 * 0.29) as usize;
    let card_h = (h as f32 * 0.17) as usize;
    let card_ys: [usize; 4] = [
        (h as f32 * 0.10) as usize,
        (h as f32 * 0.31) as usize,
        (h as f32 * 0.52) as usize,
        (h as f32 * 0.73) as usize,
    ];
    let rad: usize = 12;
    let corner_inset: Vec<usize> = (0..rad)
        .map(|dy| {
            let dist = rad as f32 - (dy as f32 + 0.5);
            let dx = ((rad as f32).powi(2) - dist * dist).max(0.0).sqrt();
            ((rad as f32 - dx).round() as usize).min(rad)
        })
        .collect();

    let mut text = TextEngine::new(None);

    let mut draw_frame = |idx: usize| {
        canvas.fill(bg_pixel);

        // Scaled video surface blit
        for dy in 0..dst_vh {
            let src_row = &video_frame[y_map[dy] * vw..(y_map[dy] + 1) * vw];
            let dst_row = &mut canvas[(dst_vy + dy) * w + dst_vx..(dst_vy + dy) * w + dst_vx + dst_vw];
            for dx in 0..dst_vw {
                dst_row[dx] = src_row[x_map[dx]];
            }
        }

        // 4 translucent rounded UI cards (rgba(36, 44, 62, 220))
        const SA: u32 = 220;
        const INV: u32 = 255 - SA;
        const SR_A: u32 = 36 * SA;
        const SG_A: u32 = 44 * SA;
        const SB_A: u32 = 62 * SA;
        for &cy in &card_ys {
            for dy in 0..card_h {
                let inset = if dy < rad {
                    corner_inset[dy]
                } else if dy + rad >= card_h {
                    corner_inset[card_h - 1 - dy]
                } else {
                    0
                };
                let row_start = (cy + dy) * w + card_x + inset;
                let row_len = card_w.saturating_sub(inset * 2);
                for px in &mut canvas[row_start..row_start + row_len] {
                    let dr = (*px >> 16) & 0xff;
                    let dg = (*px >> 8) & 0xff;
                    let db = *px & 0xff;
                    let or = (SR_A + dr * INV + 127) / 255;
                    let og = (SG_A + dg * INV + 127) / 255;
                    let ob = (SB_A + db * INV + 127) / 255;
                    *px = 0xff00_0000 | (or << 16) | (og << 8) | ob;
                }
            }
        }

        // Crisp text on each card
        if let Some(ref mut te) = text {
            // SAFETY: Reinterpreting `Vec<u32>` as byte slice `[u8]` of identical length `w * h * 4`.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(canvas.as_mut_ptr().cast::<u8>(), canvas.len() * 4)
            };
            let tx = (w as f32 * 0.69) as i32;
            let max_x = (w as f32 * 0.94) as i32;
            for (c, &cy) in card_ys.iter().enumerate() {
                let ty = (cy + card_h / 2) as i32;
                let label = format!("Layer {} · {}", c + 1, idx);
                te.draw_line_bgra(
                    bytes,
                    w as u32,
                    h as u32,
                    tx,
                    ty,
                    max_x,
                    &label,
                    16.0,
                    1.0,
                    FontRole::UiBold,
                    (0xe8, 0xee, 0xf8),
                );
            }
        }
        black_box(canvas[idx % canvas.len()]);
    };

    // Warmup 1 frame outside timed loop
    draw_frame(0);

    let mut frame_times: Vec<f64> = Vec::with_capacity(512);
    let mut frames = 0usize;
    let t_start = Instant::now();
    loop {
        let ft0 = Instant::now();
        draw_frame(frames);
        frame_times.push(ft0.elapsed().as_secs_f64() * 1000.0);
        frames += 1;
        let el = t_start.elapsed().as_secs_f64();
        if (el >= target_sec && frames >= min_frames) || el >= max_sec {
            break;
        }
    }

    let total_s = t_start.elapsed().as_secs_f64().max(1e-6);
    let fps = (frames as f64) / total_s;
    let norm_scale = ((w as f64) * (h as f64)) / ((1920 * 1080) as f64);
    let eff_1080p_fps = fps * norm_scale;
    frame_times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p95_ms = if !frame_times.is_empty() {
        let idx = ((0.95 * frame_times.len() as f64).ceil() as usize)
            .saturating_sub(1)
            .min(frame_times.len() - 1);
        frame_times[idx]
    } else {
        0.0
    };

    let mut m = Map::new();
    m.insert("fps_1080p_eq".into(), json!(round_dec(eff_1080p_fps, 2)));
    m.insert("raw_fps".into(), json!(round_dec(fps, 2)));
    m.insert("frame_p95_ms".into(), json!(round_dec(p95_ms, 2)));
    m.insert("resolution".into(), json!(format!("{w}x{h}")));
    m.insert("frames".into(), json!(frames));
    m.insert("vaapi_available".into(), json!(va_avail));
    m.insert("hw_decode".into(), json!(hw_dec));
    m.insert("profiles".into(), json!(profiles));
    m.insert("elapsed_ms".into(), json!(round_dec(total_s * 1000.0, 2)));
    m
}

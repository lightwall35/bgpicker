//! GLSL shaders (supporting both OpenGL ES 3.0 and Desktop OpenGL 3.3 Core)
//! porting `shaders/wallpaper-transition.frag`, `shaders/kawase-down.frag`,
//! and `shaders/kawase-up.frag`.

use glow::HasContext;

use crate::error::{GfxError, Result};
use crate::math::TransitionSpec;

pub(crate) const SCREEN_QUAD_VERT_BODY: &str = r#"
out vec2 v_uv;
void main() {
    // Fullscreen triangle covering NDC [-1, 1]^2.
    // Screen UV (0, 0) = top-left, (1, 1) = bottom-right, matching Qt ShaderEffect.
    vec2 pos = vec2((gl_VertexID == 1) ? 3.0 : -1.0, (gl_VertexID == 2) ? 3.0 : -1.0);
    gl_Position = vec4(pos, 0.0, 1.0);
    v_uv = vec2(pos.x * 0.5 + 0.5, 0.5 - pos.y * 0.5);
}
"#;

const FBO_QUAD_VERT_BODY: &str = r#"
out vec2 v_uv;
void main() {
    // Fullscreen triangle for sampling GL framebuffer textures upright.
    vec2 pos = vec2((gl_VertexID == 1) ? 3.0 : -1.0, (gl_VertexID == 2) ? 3.0 : -1.0);
    gl_Position = vec4(pos, 0.0, 1.0);
    v_uv = pos * 0.5 + 0.5;
}
"#;

const SAMPLE_SLOT_GLSL: &str = r#"
vec4 sampleSlot(sampler2D primaryTex, sampler2D uvTex, int mode, vec2 uv) {
    if (mode == 2) {
        // BT.709 limited-range NV12 -> RGB
        float y = texture(primaryTex, uv).r;
        vec2 cbcr = texture(uvTex, uv).rg - vec2(0.5, 0.5);
        float yScaled = (y - 16.0 / 255.0) * (255.0 / 219.0);
        float r = yScaled + 1.5748 * cbcr.y;
        float g = yScaled - 0.1873 * cbcr.x - 0.4681 * cbcr.y;
        float b = yScaled + 1.8556 * cbcr.x;
        return vec4(clamp(vec3(r, g, b), 0.0, 1.0), 1.0);
    }
    // Mode 3 samples a scene rendered into an OpenGL framebuffer.
    vec4 c = texture(primaryTex, mode == 3 ? vec2(uv.x, 1.0 - uv.y) : uv);
    if (mode == 1) {
        c = c.bgra;
    }
    return c;
}
"#;

const SLOT_BLIT_FRAG_BODY: &str = r#"
in vec2 v_uv;
out vec4 fragColor;

uniform int u_mode; // 0 = rgba, 1 = bgra_swizzle, 2 = nv12
uniform sampler2D u_source;
uniform sampler2D u_uvSource;

void main() {
    fragColor = sampleSlot(u_source, u_uvSource, u_mode, v_uv);
}
"#;

const TRANSITION_FRAG_BODY: &str = r#"
in vec2 v_uv;
out vec4 fragColor;

uniform float u_transitionProgress;
uniform int u_effectKind;
uniform vec2 u_resolution;
uniform vec4 u_oldRect;
uniform vec4 u_newRect;
uniform vec2 u_origin;
uniform vec2 u_direction;
uniform vec2 u_wave;
uniform float u_opacity;

uniform int u_oldMode; // 0 = rgba, 1 = bgra_swizzle, 2 = nv12
uniform int u_newMode; // 0 = rgba, 1 = bgra_swizzle, 2 = nv12

uniform sampler2D u_oldSource;
uniform sampler2D u_oldUvSource;
uniform sampler2D u_newSource;
uniform sampler2D u_newUvSource;

float easeOutCubic(float t) {
    float x = clamp(t, 0.0, 1.0);
    float inv = 1.0 - x;
    return 1.0 - inv * inv * inv;
}

float easeOutBack(float t, float s) {
    float x = clamp(t, 0.0, 1.0) - 1.0;
    return 1.0 + (s + 1.0) * x * x * x + s * x * x;
}

float easeInOutCubic(float t) {
    float x = clamp(t, 0.0, 1.0);
    return x < 0.5 ? 4.0 * x * x * x : 1.0 - pow(-2.0 * x + 2.0, 3.0) * 0.5;
}

float easeInOutQuart(float t) {
    float x = clamp(t, 0.0, 1.0);
    return x < 0.5 ? 8.0 * x * x * x * x : 1.0 - pow(-2.0 * x + 2.0, 4.0) * 0.5;
}

vec4 sampleSlotClamped(sampler2D primaryTex, sampler2D uvTex, int mode, vec2 uv) {
    return sampleSlot(primaryTex, uvTex, mode, clamp(uv, vec2(0.001), vec2(0.999)));
}

vec4 sampleFrosted(
    sampler2D primaryTex,
    sampler2D uvTex,
    int mode,
    vec2 uv,
    vec2 rectSize,
    float pxScale
) {
    vec2 r = (pxScale * 14.0) / max(rectSize, vec2(1.0));
    vec4 acc = sampleSlotClamped(primaryTex, uvTex, mode, uv) * 0.16;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2( 0.50,  0.15) * r) * 0.10;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2(-0.50, -0.15) * r) * 0.10;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2(-0.15,  0.50) * r) * 0.10;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2( 0.15, -0.50) * r) * 0.10;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2( 0.92, -0.38) * r) * 0.08;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2(-0.92,  0.38) * r) * 0.08;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2( 0.38,  0.92) * r) * 0.08;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2(-0.38, -0.92) * r) * 0.08;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2( 1.25,  0.75) * r) * 0.03;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2(-1.25, -0.75) * r) * 0.03;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2(-0.75,  1.25) * r) * 0.03;
    acc += sampleSlotClamped(primaryTex, uvTex, mode, uv + vec2( 0.75, -1.25) * r) * 0.03;
    vec3 glass = mix(acc.rgb, vec3(0.94, 0.96, 1.0), 0.24);
    return vec4(glass, 1.0);
}

vec4 evalCurtainStrip(
    float idx,
    float p,
    vec2 pixel,
    float pxScale,
    vec2 newUV,
    vec4 after
) {
    bool goUp = mod(idx, 2.0) < 0.5;
    float layerGap = 0.10;
    float stagger = 0.042;
    float travel = 0.564;
    float pMain = easeInOutCubic((p - idx * stagger) / travel);
    float pAcc = easeInOutCubic((p - layerGap - idx * stagger) / travel);

    float spanH = u_resolution.y + 6.0;
    float offMain = pMain * spanH;
    float dyMain = goUp ? -offMain : offMain;
    float topMain = dyMain - 1.0;
    float botMain = dyMain + u_resolution.y + 1.0;
    float covMain = smoothstep(-0.75, 0.75, pixel.y - topMain)
                  * smoothstep(-0.75, 0.75, botMain - pixel.y);

    float offAcc = pAcc * spanH;
    float dyAcc = goUp ? -offAcc : offAcc;
    float topAcc = dyAcc - 1.0;
    float botAcc = dyAcc + u_resolution.y + 1.0;
    float covAcc = smoothstep(-0.75, 0.75, pixel.y - topAcc)
                 * smoothstep(-0.75, 0.75, botAcc - pixel.y);

    vec2 shiftedOldUV = (vec2(pixel.x, pixel.y - dyMain) - u_oldRect.xy) / max(u_oldRect.zw, vec2(1.0));
    vec4 slidingBefore = sampleSlotClamped(u_oldSource, u_oldUvSource, u_oldMode, shiftedOldUV);

    float frostMask = clamp(covAcc * (1.0 - covMain), 0.0, 1.0);
    vec4 base = after;
    if (frostMask > 0.001) {
        vec4 frost = sampleFrosted(u_newSource, u_newUvSource, u_newMode, newUV, u_newRect.zw, pxScale);
        float mainEdgeY = goUp ? botMain : topMain;
        float accEdgeY = goUp ? botAcc : topAcc;
        float rim = max(
            smoothstep(2.0, 0.0, abs(pixel.y - mainEdgeY)) * step(0.001, pMain) * step(pMain, 0.999),
            smoothstep(2.0, 0.0, abs(pixel.y - accEdgeY)) * step(0.001, pAcc) * step(pAcc, 0.999)
        );
        frost.rgb = mix(frost.rgb, vec3(1.0), 0.16 * rim);
        base = mix(after, frost, frostMask);
    }
    return mix(base, slidingBefore, covMain);
}

vec3 evalBubbleParticles(vec2 pixel, vec2 origin, float maxR, float p, vec3 rgb) {
    const vec4 BUBBLE_SPECS[11] = vec4[11](
        vec4(0.11, 0.72, 34.0, 120.0),
        vec4(0.28, 0.86, 24.0, 145.0),
        vec4(0.22, 0.46, 46.0, 105.0),
        vec4(0.39, 0.68, 30.0, 130.0),
        vec4(0.46, 0.30, 52.0,  95.0),
        vec4(0.58, 0.78, 38.0, 125.0),
        vec4(0.64, 0.48, 26.0, 150.0),
        vec4(0.75, 0.24, 44.0, 110.0),
        vec4(0.84, 0.66, 36.0, 135.0),
        vec4(0.90, 0.36, 28.0, 140.0),
        vec4(0.14, 0.22, 40.0, 115.0)
    );
    const float T_POP = 0.22;
    const float POP_DUR = 0.18;
    float bScale = min(u_resolution.x, u_resolution.y) / 1080.0;

    for (int i = 0; i < 11; i++) {
        vec4 spec = BUBBLE_SPECS[i];
        vec2 basePos = spec.xy * u_resolution;
        float distFrac = clamp(length(basePos - origin) / maxR, 0.0, 1.0);
        float tIn = 0.08 + distFrac * 0.50;
        float age = p - tIn;
        if (age <= 0.0 || age >= T_POP + POP_DUR) {
            continue;
        }

        float fi = float(i);
        float phase = fi * 1.93 + 0.7;
        float freq = 10.5 + mod(fi * 2.7, 5.0);
        vec2 bPos = basePos + vec2(
            sin(p * freq + phase) * 10.0 * bScale,
            -age * spec.w * bScale
        );
        float baseR = spec.z * bScale;
        float d = length(pixel - bPos);
        if (d > baseR * 2.15 + 6.0 * bScale + 2.0) {
            continue;
        }

        if (age < T_POP) {
            float sc = max(0.0, easeOutBack(age / 0.13, 2.0));
            float r = baseR * sc;
            if (r > 0.5) {
                float covBody = (1.0 - smoothstep(-0.75, 0.75, d - r)) * 0.22;
                float covRim = (1.0 - smoothstep(0.0, max(1.0, 1.8 * bScale), abs(d - r + 1.0 * bScale))) * 0.38;
                vec2 hPos = bPos + vec2(-0.38, -0.38) * r;
                float hr = r * 0.22;
                float covHi = (1.0 - smoothstep(-0.75, 0.75, length(pixel - hPos) - hr)) * 0.56;
                rgb = mix(rgb, vec3(1.0), covBody);
                rgb = mix(rgb, vec3(1.0), covRim);
                rgb = mix(rgb, vec3(1.0), covHi);
            }
        } else {
            float q = clamp((age - T_POP) / POP_DUR, 0.0, 1.0);
            float rr = baseR * (1.0 + 0.85 * easeOutCubic(q));
            float th = max(0.8, 4.5 * bScale * (1.0 - q));
            float ringCov = (1.0 - smoothstep(-0.75, 0.75, abs(d - rr) - th * 0.5)) * 0.76 * (1.0 - q);
            rgb = mix(rgb, vec3(1.0), ringCov);
        }
    }
    return rgb;
}

float sdRoundedBox(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - (b - vec2(r));
    return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

float tileWaveDelay(float ci, float ri, float cols, float rows) {
    float denom = max((cols - 1.0) + (rows - 1.0) * 1.15, 1.0);
    float base = (ci + ri * 1.15) / denom;
    float jitter = fract(sin(ci * 127.1 + ri * 311.7) * 43758.5453) * 0.07 - 0.035;
    return clamp(base + jitter, 0.0, 1.0);
}

vec4 evalTileFlip(vec2 pixel, float p, float pxScale, vec2 oldUV, vec2 newUV, vec4 before, vec4 after) {
    float rows = 9.0;
    float cell = max(u_resolution.y / rows, 1.0);
    float cols = ceil(u_resolution.x / cell);
    float ox = (u_resolution.x - cols * cell) * 0.5;
    float ci = clamp(floor((pixel.x - ox) / cell), 0.0, cols - 1.0);
    float ri = clamp(floor(pixel.y / cell), 0.0, rows - 1.0);

    float dn = tileWaveDelay(ci, ri, cols, rows);
    float q = clamp((p - dn * 0.44) / 0.56, 0.0, 1.0);
    if (q <= 0.0001) {
        return before;
    }
    if (q >= 0.9999) {
        return after;
    }

    vec2 center = vec2(ox + (ci + 0.5) * cell, (ri + 0.5) * cell);
    vec2 local = pixel - center;
    float halfCell = cell * 0.5;

    float e = easeInOutCubic(q);
    float theta = e * 3.14159265;
    float cosT = cos(theta);
    float sinT = sin(theta);
    bool showNew = e >= 0.5;
    float fw = max(abs(cosT), 0.0005);
    float airScale = 1.0 - 0.12 * sinT;
    float signFace = showNew ? -1.0 : 1.0;

    float nx = local.x / max(halfCell * fw * airScale, 0.001);
    float perspY = airScale * (1.0 + signFace * clamp(nx, -1.0, 1.0) * sinT * 0.12);
    float halfW = halfCell * fw * airScale;
    float halfH = halfCell * perspY;
    float cornerR = min(halfCell * 0.16 * sinT, min(halfW, halfH));
    float pad = 0.75 * (1.0 - sinT);

    float sd = sdRoundedBox(local, vec2(halfW + pad, halfH + pad), cornerR);
    float tileCov = (1.0 - smoothstep(-0.75, 0.75, sd)) * smoothstep(0.012, 0.045, fw);

    // Translucent frosted backdrop inside gaps between flipping tiles.
    vec4 gapColor = mix(before, after, e);
    if (tileCov < 0.999) {
        vec4 fOld = sampleFrosted(u_oldSource, u_oldUvSource, u_oldMode, oldUV, u_oldRect.zw, pxScale);
        vec4 fNew = sampleFrosted(u_newSource, u_newUvSource, u_newMode, newUV, u_newRect.zw, pxScale);
        gapColor = vec4(mix(fOld.rgb, fNew.rgb, e) * 0.88, 1.0);
    }

    if (tileCov <= 0.001) {
        return gapColor;
    }

    vec2 tileLocal = clamp(vec2(nx * halfCell, local.y / max(perspY, 0.001)), vec2(-halfCell), vec2(halfCell));
    vec2 samplePx = center + tileLocal;
    vec4 tileCol;
    if (showNew) {
        vec2 uv = (samplePx - u_newRect.xy) / max(u_newRect.zw, vec2(1.0));
        tileCol = sampleSlotClamped(u_newSource, u_newUvSource, u_newMode, uv);
    } else {
        vec2 uv = (samplePx - u_oldRect.xy) / max(u_oldRect.zw, vec2(1.0));
        tileCol = sampleSlotClamped(u_oldSource, u_oldUvSource, u_oldMode, uv);
    }

    float shade = mix(0.68, 1.0, pow(fw, 0.45));
    tileCol.rgb *= shade;
    if (showNew) {
        float sheen = smoothstep(0.32, 0.0, abs(nx - (e - 0.72) * 3.8)) * sinT * 0.22;
        tileCol.rgb = mix(tileCol.rgb, vec3(1.0), sheen);
    }
    float rim = smoothstep(1.8 * pxScale, 0.0, abs(sd + 0.8 * pxScale)) * sinT * 0.24;
    tileCol.rgb = mix(tileCol.rgb, vec3(1.0), rim);
    return mix(gapColor, tileCol, tileCov);
}

vec4 evalTileSpin(vec2 pixel, float p, float pxScale, vec2 oldUV, vec2 newUV, vec4 before, vec4 after) {
    float rows = 9.0;
    float cell = max(u_resolution.y / rows, 1.0);
    float cols = ceil(u_resolution.x / cell);
    float ox = (u_resolution.x - cols * cell) * 0.5;
    float ci = clamp(floor((pixel.x - ox) / cell), 0.0, cols - 1.0);
    float ri = clamp(floor(pixel.y / cell), 0.0, rows - 1.0);

    float dn = tileWaveDelay(ci, ri, cols, rows);
    float q = clamp((p - dn * 0.44) / 0.56, 0.0, 1.0);
    if (q <= 0.0001) {
        return before;
    }
    if (q >= 0.9999) {
        return after;
    }

    vec2 center = vec2(ox + (ci + 0.5) * cell, (ri + 0.5) * cell);
    vec2 local = pixel - center;
    float halfCell = cell * 0.5;

    // Overlapping two-stage tile handoff: outgoing old tile rounds & spins out
    // while incoming new tile spins in from center over a translucent frosted gap.
    float uOld = easeInOutCubic(q / 0.58);
    float sOld = 1.0 - uOld;
    float uNew = easeInOutCubic((q - 0.36) / 0.64);
    float sNew = uNew;

    float covOld = 0.0;
    float sdOld = 10.0;
    vec2 srcOldLocal = local;
    if (sOld > 0.005) {
        float angOld = 0.785398 * uOld * uOld;
        float ca = cos(angOld);
        float sa = sin(angOld);
        vec2 rotOld = vec2(ca * local.x + sa * local.y, -sa * local.x + ca * local.y);
        float fit = max(1.0, abs(ca) + abs(sa) * 0.65);
        float hOld = halfCell * sOld / fit + 0.85 * pow(sOld, 4.0);
        float rOld = min(hOld * min(1.0, uOld * 1.45) * 0.78, hOld);
        sdOld = sdRoundedBox(rotOld, vec2(hOld), rOld);
        covOld = (1.0 - smoothstep(-0.75, 0.75, sdOld)) * smoothstep(0.0, 0.15, sOld);
        srcOldLocal = clamp(rotOld / max(hOld / halfCell, 0.08), vec2(-halfCell), vec2(halfCell));
    }

    float covNew = 0.0;
    float sdNew = 10.0;
    vec2 srcNewLocal = local;
    if (sNew > 0.005) {
        float invNew = 1.0 - uNew;
        float angNew = -0.785398 * invNew * invNew;
        float ca = cos(angNew);
        float sa = sin(angNew);
        vec2 rotNew = vec2(ca * local.x + sa * local.y, -sa * local.x + ca * local.y);
        float fit = max(1.0, abs(ca) + abs(sa) * 0.65);
        float hNew = halfCell * sNew / fit + 0.85 * pow(sNew, 4.0);
        float rNew = min(hNew * invNew * 0.82, hNew);
        sdNew = sdRoundedBox(rotNew, vec2(hNew), rNew);
        covNew = (1.0 - smoothstep(-0.75, 0.75, sdNew)) * smoothstep(0.0, 0.12, sNew);
        srcNewLocal = clamp(rotNew / max(hNew / halfCell, 0.08), vec2(-halfCell), vec2(halfCell));
    }

    // Translucent frosted backdrop only when neither tile fully covers this pixel.
    vec4 col = mix(before, after, q);
    if (covNew < 0.999 && covOld < 0.999) {
        vec4 fOld = sampleFrosted(u_oldSource, u_oldUvSource, u_oldMode, oldUV, u_oldRect.zw, pxScale);
        vec4 fNew = sampleFrosted(u_newSource, u_newUvSource, u_newMode, newUV, u_newRect.zw, pxScale);
        col = vec4(mix(fOld.rgb, fNew.rgb, q), 1.0);
    }

    if (covOld > 0.001) {
        vec2 uvOld = (center + srcOldLocal - u_oldRect.xy) / max(u_oldRect.zw, vec2(1.0));
        vec4 oldTile = sampleSlotClamped(u_oldSource, u_oldUvSource, u_oldMode, uvOld);
        float rimOld = smoothstep(1.8 * pxScale, 0.0, abs(sdOld + 0.8 * pxScale)) * uOld * 0.22;
        oldTile.rgb = mix(oldTile.rgb, vec3(1.0), rimOld);
        col = mix(col, oldTile, covOld);
    }

    if (covNew > 0.001) {
        vec2 uvNew = (center + srcNewLocal - u_newRect.xy) / max(u_newRect.zw, vec2(1.0));
        vec4 newTile = sampleSlotClamped(u_newSource, u_newUvSource, u_newMode, uvNew);
        float rimNew = smoothstep(1.8 * pxScale, 0.0, abs(sdNew + 0.8 * pxScale)) * (1.0 - uNew) * 0.28;
        newTile.rgb = mix(newTile.rgb, vec3(1.0), rimNew);
        col = mix(col, newTile, covNew);
    }

    return col;
}

float easeOutExpo(float t) {
    float x = clamp(t, 0.0, 1.0);
    return x >= 1.0 ? 1.0 : 1.0 - pow(2.0, -10.0 * x);
}

float sdCapsule(vec2 p, vec2 a, vec2 b, float r) {
    vec2 pa = p - a;
    vec2 ba = b - a;
    float h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-5), 0.0, 1.0);
    return length(pa - ba * h) - r;
}

vec4 evalSliceSplit(vec2 pixel, float p, float pxScale, vec2 newUV, vec4 before, vec4 after) {
    // Second half of Slice: a 17-degree luminous slash cuts across the old wallpaper,
    // then the two halves rigidly fly apart (normal separation + 30% tangential slide)
    // with trailing frosted-glass halves and soft cast shadow revealing the new wallpaper.
    float W = u_resolution.x;
    float H = u_resolution.y;
    float k = 0.30573068; // tan(17 deg)
    float c = 0.95630476; // cos(17 deg)
    vec2 nv = vec2(c, k * c);
    vec2 td = vec2(-k * c, c);
    float fmax = c * (W * 0.5 + H * 0.5 * k) + 12.0 * pxScale;

    float f = ((pixel.x - W * 0.5) + (pixel.y - H * 0.5) * k) * c;

    float tSplit = 0.18;
    float sGap = 0.12;
    float sDur = 1.0 - tSplit - sGap; // 0.70

    float dMain = easeInOutQuart((p - tSplit) / sDur);
    float dAcc = easeInOutQuart((p - tSplit - sGap) / sDur);

    vec4 col = after;

    if (dMain <= 0.0001) {
        col = before;
    } else {
        float sepMain = dMain * fmax;
        float sepAcc = dAcc * fmax;
        float slMain = sepMain * 0.30;
        float slAcc = sepAcc * 0.30;
        vec2 offMain = nv * sepMain + td * slMain;
        vec2 offAcc = nv * sepAcc + td * slAcc;

        // Trailing frosted-glass halves sitting inside the newly opened gap.
        if (dAcc < 0.9999) {
            float covAcc = 0.0;
            for (int h = 0; h < 2; h++) {
                float sgn = h == 0 ? 1.0 : -1.0;
                vec2 srcPx = pixel - sgn * offAcc;
                float fSrc = ((srcPx.x - W * 0.5) + (srcPx.y - H * 0.5) * k) * c;
                float halfCov = smoothstep(-0.75, 0.75, sgn * fSrc);
                float rectCov = smoothstep(-0.75, 0.75, min(srcPx.x, W - srcPx.x))
                    * smoothstep(-0.75, 0.75, min(srcPx.y, H - srcPx.y));
                covAcc = max(covAcc, halfCov * rectCov);
            }
            if (covAcc > 0.001) {
                vec4 frost = sampleFrosted(u_newSource, u_newUvSource, u_newMode, newUV, u_newRect.zw, pxScale);
                float rimAcc = smoothstep(2.0 * pxScale, 0.0, abs(abs(f) - sepAcc))
                    * step(0.001, dAcc) * step(dAcc, 0.999);
                frost.rgb = mix(frost.rgb, vec3(1.0), 0.20 * rimAcc);
                col = mix(col, frost, covAcc * 0.90);
            }
        }

        // Soft cast shadow just inside the gap from the retreating main halves.
        if (dMain < 0.9999) {
            float gapDist = sepMain - abs(f);
            float shW = 24.0 * pxScale;
            float sh = smoothstep(shW, 0.0, gapDist) * step(0.0, gapDist) * 0.22 * (1.0 - dMain);
            col.rgb *= (1.0 - sh);
        }

        // Rigidly translating old wallpaper halves (zero warping or stretching).
        if (dMain < 0.9999) {
            float sgn = f >= 0.0 ? 1.0 : -1.0;
            vec2 srcPx = pixel - sgn * offMain;
            float fSrc = ((srcPx.x - W * 0.5) + (srcPx.y - H * 0.5) * k) * c;
            float halfCov = smoothstep(-0.75, 0.75, sgn * fSrc);
            float rectCov = smoothstep(-0.75, 0.75, min(srcPx.x, W - srcPx.x))
                * smoothstep(-0.75, 0.75, min(srcPx.y, H - srcPx.y));
            float covMain = halfCov * rectCov;
            if (covMain > 0.001) {
                vec2 shiftedOldUV = (srcPx - u_oldRect.xy) / max(u_oldRect.zw, vec2(1.0));
                vec4 halfOld = sampleSlotClamped(u_oldSource, u_oldUvSource, u_oldMode, shiftedOldUV);
                float rimMain = smoothstep(2.2 * pxScale, 0.0, abs(fSrc)) * step(0.001, dMain);
                halfOld.rgb = mix(halfOld.rgb, vec3(1.0), 0.28 * rimMain);
                col = mix(col, halfOld, covMain);
            }
        }
    }

    // White luminous diagonal slash beam racing top-right -> bottom-left right before split.
    float pSlash = p / 0.22;
    float thin = 1.0 - easeOutCubic((p - tSplit - 0.02) / 0.16);
    if (pSlash > 0.0 && thin > 0.001) {
        float ext = 40.0 * pxScale;
        vec2 aPt = vec2(W * 0.5 + (H * 0.5 + ext) * k, -ext);
        vec2 bPt = vec2(W * 0.5 - (H * 0.5 + ext) * k, H + ext);
        vec2 endPt = mix(aPt, bPt, easeOutExpo(pSlash));
        float r = 6.5 * pxScale * thin;
        float sdLine = sdCapsule(pixel, aPt, endPt, r);
        float glow = (1.0 - smoothstep(0.0, 14.0 * pxScale * thin + 1.0, sdLine)) * 0.35 * thin;
        float core = 1.0 - smoothstep(-0.75, 0.75, sdLine);
        col.rgb = mix(col.rgb, vec3(1.0), max(glow, core));
    }

    return col;
}

float cubicBezier(float x1, float y1, float x2, float y2, float t) {
    float xTarget = clamp(t, 0.0, 1.0);
    if (xTarget <= 0.0) {
        return 0.0;
    }
    if (xTarget >= 1.0) {
        return 1.0;
    }
    float u = xTarget;
    for (int i = 0; i < 6; i++) {
        float iu = 1.0 - u;
        float x = 3.0 * iu * iu * u * x1 + 3.0 * iu * u * u * x2 + u * u * u;
        float dx = 3.0 * iu * iu * x1 + 6.0 * iu * u * (x2 - x1) + 3.0 * u * u * (1.0 - x2);
        if (abs(dx) < 1e-6) {
            break;
        }
        u = clamp(u - (x - xTarget) / dx, 0.0, 1.0);
    }
    float iu = 1.0 - u;
    return 3.0 * iu * iu * u * y1 + 3.0 * iu * u * u * y2 + u * u * u;
}

vec4 evalCardToss(vec2 pixel, float p, float pxScale, vec4 before, vec4 after) {
    // Old wallpaper lifts off into a rounded card with drop shadow, takes a small
    // wind-up (ease-in-back), then flicks off to the left with a gentle -9 deg tilt.
    if (p <= 0.0001) {
        return before;
    }
    float W = u_resolution.x;
    float H = u_resolution.y;
    float lift = cubicBezier(0.30, 0.0, 0.12, 1.0, p / 0.54);
    float u = clamp((p - 0.14) / 0.86, 0.0, 1.0);
    float bk = 0.85;
    float e = (bk + 1.0) * u * u * u - bk * u * u;

    float s = (1.0 - 0.15 * lift) * (1.0 - 0.05 * u * u);
    float r = 36.0 * pxScale * smoothstep(0.0, 0.34, p);
    float cx = W * 0.5 - 1.38 * W * e;
    float cy = H * 0.5 + 0.07 * H * e;
    float th = -0.15707963 * e; // -9 degrees
    float cs = cos(th);
    float sn = sin(th);
    vec2 halfSize = vec2(W, H) * 0.5;

    vec4 col = after;

    // Soft cast drop shadow beneath the lifted card.
    float shStrength = 0.36 * lift * (1.0 - smoothstep(0.88, 1.0, u));
    float shW = 80.0 * pxScale;
    if (shStrength > 0.003) {
        vec2 shRel = vec2(pixel.x - cx, pixel.y - 34.0 * pxScale * lift - cy);
        vec2 shLocal = vec2(cs * shRel.x + sn * shRel.y, -sn * shRel.x + cs * shRel.y) / s;
        float sdShadow = sdRoundedBox(shLocal, halfSize, r / s) * s;
        float shAlpha = shStrength * (1.0 - smoothstep(-0.45 * shW, shW, sdShadow));
        col.rgb = mix(col.rgb, vec3(0.08, 0.06, 0.12), shAlpha);
    }

    // Rigid similarity-transformed old wallpaper card (zero warping).
    vec2 rel = pixel - vec2(cx, cy);
    vec2 qLocal = vec2(cs * rel.x + sn * rel.y, -sn * rel.x + cs * rel.y) / s;
    float sd = sdRoundedBox(qLocal, halfSize, r / s) * s;
    float cov = 1.0 - smoothstep(-0.75, 0.75, sd);
    if (cov > 0.001) {
        vec2 samplePx = qLocal + halfSize;
        vec2 oldCardUV = (samplePx - u_oldRect.xy) / max(u_oldRect.zw, vec2(1.0));
        vec4 cardCol = sampleSlotClamped(u_oldSource, u_oldUvSource, u_oldMode, oldCardUV);
        float rim = clamp(1.0 - abs(sd + 2.2 * pxScale) / (1.3 * pxScale), 0.0, 1.0) * 0.30 * lift;
        cardCol.rgb = mix(cardCol.rgb, vec3(1.0), rim);
        col = mix(col, cardCol, cov);
    }

    return col;
}

vec4 evalCameraIris(vec2 pixel, float p, float pxScale, vec4 before, vec4 after) {
    // 7-blade camera aperture rotating 64 degrees as it opens from the center,
    // with overlapping blade seam shadows, crisp edge highlights, and inner cast shadow.
    float W = u_resolution.x;
    float H = u_resolution.y;
    float pe = cubicBezier(0.50, 0.0, 0.30, 1.0, p);
    if (pe <= 0.0001) {
        return before;
    }

    vec2 rPos = pixel - vec2(W, H) * 0.5;
    float phi0 = -1.57079633; // -pi/2
    float rot = 1.11701072;   // 64 degrees
    float phi = phi0 + rot * pe;
    float hEnd = length(vec2(W, H) * 0.5) + 42.0 * pxScale;
    float h = pe * hEnd - 1.0;
    float rho = max(h, 0.0) / 0.90096887; // cos(pi / 7)

    float ds[7];
    float sdPoly = -1e9;
    for (int k = 0; k < 7; k++) {
        float a = phi + 0.89759790 * float(k); // 2*pi/7
        float d = rPos.x * cos(a) + rPos.y * sin(a) - h;
        ds[k] = d;
        sdPoly = max(sdPoly, d);
    }

    float cov = smoothstep(-0.75, 0.75, sdPoly);
    float ov = smoothstep(0.0, 0.05, pe);

    // New wallpaper inside the opening aperture with a soft cast shadow from the blades.
    vec4 col = after;
    float innerSh = (1.0 - smoothstep(0.0, 34.0 * pxScale, -sdPoly)) * (1.0 - cov) * 0.22 * ov;
    col.rgb = mix(col.rgb, vec3(0.08, 0.06, 0.04), innerSh);

    if (cov > 0.001) {
        vec3 bladeRgb = before.rgb;
        if (ov > 0.002) {
            float sw = 26.0 * pxScale;
            float shade = 0.0;
            float hl = 0.0;
            for (int k = 0; k < 7; k++) {
                float a = phi + 0.89759790 * float(k);
                vec2 tang = vec2(-sin(a), cos(a));
                float av = a + 0.44879895; // pi/7
                vec2 vert = vec2(rho * cos(av), rho * sin(av));
                float sAlong = dot(rPos - vert, tang);
                float start = clamp(sAlong / (4.0 * pxScale) + 0.5, 0.0, 1.0);
                float dk = ds[k];
                float under = clamp(0.5 - dk, 0.0, 1.0) * (1.0 - smoothstep(0.0, sw, -dk));
                shade = max(shade, under * start);
                float edgeHl = clamp(1.0 - abs(dk - 1.0 * pxScale) / (1.0 * pxScale), 0.0, 1.0);
                hl = max(hl, edgeHl * start);
            }
            bladeRgb = mix(bladeRgb, vec3(0.10, 0.07, 0.04), 0.22 * ov * shade);
            bladeRgb = mix(bladeRgb, vec3(1.0), 0.42 * ov * hl);
            float lip = clamp(1.0 - abs(sdPoly - 1.2 * pxScale) / (1.2 * pxScale), 0.0, 1.0);
            bladeRgb = mix(bladeRgb, vec3(1.0), 0.50 * ov * lip);
        }
        col = mix(col, vec4(bladeRgb, 1.0), cov);
    }

    return col;
}

void main() {
    vec2 pixel = v_uv * u_resolution;
    vec2 oldUV = (pixel - u_oldRect.xy) / max(u_oldRect.zw, vec2(1.0));
    vec2 newUV = (pixel - u_newRect.xy) / max(u_newRect.zw, vec2(1.0));
    vec4 before = sampleSlot(u_oldSource, u_oldUvSource, u_oldMode, oldUV);
    vec4 after = sampleSlot(u_newSource, u_newUvSource, u_newMode, newUV);

    float p = clamp(u_transitionProgress, 0.0, 1.0);
    if (p <= 0.0) {
        fragColor = before * u_opacity;
        return;
    }
    if (p >= 1.0) {
        fragColor = after * u_opacity;
        return;
    }

    vec4 outColor = mix(before, after, p);
    float pxScale = max(min(u_resolution.x, u_resolution.y) / 1080.0, 0.6);

    if (u_effectKind == 1 || u_effectKind == 2) {
        float span = max(dot(abs(u_direction), u_resolution), 1.0);
        float coordinate = dot(pixel - u_resolution * 0.5, u_direction) / span + 0.5;
        if (u_effectKind == 2) {
            vec2 tangent = vec2(-u_direction.y, u_direction.x);
            coordinate += sin(dot(pixel, tangent) / max(u_wave.x, 1.0) * 6.2831853) * u_wave.y / span;
        }
        float edge = 1.5 / span;
        float extra = u_effectKind == 2 ? u_wave.y / span : 0.0;
        float threshold = mix(-extra - edge, 1.0 + extra + edge, p);
        float mask = 1.0 - smoothstep(threshold - edge, threshold + edge, coordinate);
        outColor = mix(before, after, mask);
    } else if (u_effectKind == 3 || u_effectKind == 4) {
        vec2 center = u_origin * u_resolution;
        float radius = max(length(max(center, u_resolution - center)), 1.0);
        float distance = length(pixel - center) / radius;
        float edge = 1.5 / radius;
        float mask = u_effectKind == 3
            ? 1.0 - smoothstep(p - edge, p + edge, distance)
            : smoothstep(1.0 - p - edge, 1.0 - p + edge, distance);
        outColor = mix(before, after, mask);
    } else if (u_effectKind == 6) {
        // 7 horizontal alternating strips sweeping from left/right with 14-degree slanted fronts
        // and a translucent frosted-glass leading band.
        float skew = 0.249328;
        float bh = max(u_resolution.y / 7.0, 1.0);
        float idx = clamp(floor(pixel.y / bh), 0.0, 6.0);
        bool fromLeft = mod(idx, 2.0) < 0.5;
        float localY = pixel.y - idx * bh;
        float slant = (localY - bh * 0.5) * skew;
        float span = u_resolution.x + bh * skew + 4.0;

        float layerGap = 0.14;
        float stagger = 0.055;
        float travel = 0.53;
        float pAcc = easeInOutQuart((p - idx * stagger) / travel);
        float pMain = easeInOutQuart((p - layerGap - idx * stagger) / travel);

        float leadAcc = pAcc * span;
        float leadMain = pMain * span;
        float edgeAcc = fromLeft
            ? (leadAcc - bh * 0.5 * skew - 2.0 - slant)
            : (u_resolution.x - leadAcc + bh * 0.5 * skew + 2.0 - slant);
        float edgeMain = fromLeft
            ? (leadMain - bh * 0.5 * skew - 2.0 - slant)
            : (u_resolution.x - leadMain + bh * 0.5 * skew + 2.0 - slant);

        float covAcc = fromLeft
            ? smoothstep(-0.75, 0.75, edgeAcc - pixel.x)
            : smoothstep(-0.75, 0.75, pixel.x - edgeAcc);
        float covMain = fromLeft
            ? smoothstep(-0.75, 0.75, edgeMain - pixel.x)
            : smoothstep(-0.75, 0.75, pixel.x - edgeMain);

        float frostMask = clamp(covAcc * (1.0 - covMain), 0.0, 1.0);
        vec4 base = before;
        if (frostMask > 0.001) {
            vec4 frost = sampleFrosted(u_oldSource, u_oldUvSource, u_oldMode, oldUV, u_oldRect.zw, pxScale);
            float rimAcc = smoothstep(2.0, 0.0, abs(pixel.x - edgeAcc)) * step(0.001, pAcc) * step(pAcc, 0.999);
            float rimMain = smoothstep(2.0, 0.0, abs(pixel.x - edgeMain)) * step(0.001, pMain) * step(pMain, 0.999);
            frost.rgb = mix(frost.rgb, vec3(1.0), 0.16 * max(rimAcc, rimMain));
            base = mix(before, frost, frostMask);
        }
        outColor = mix(base, after, covMain);
    } else if (u_effectKind == 7) {
        // 9 tilted 14-degree vertical strips of the old wallpaper sliding alternately up/down
        // with a trailing translucent frosted-glass curtain revealing the new wallpaper.
        float skew = 0.249328;
        float u = pixel.x + (pixel.y - u_resolution.y * 0.5) * skew;
        float umin = -u_resolution.y * 0.5 * skew - 2.0;
        float umax = u_resolution.x + u_resolution.y * 0.5 * skew + 2.0;
        float bw = max((umax - umin) / 9.0, 1.0);
        float uNorm = clamp((u - umin) / bw, 0.0, 8.9999);
        float idx = floor(uNorm);
        float fracU = uNorm - idx;

        vec4 c0 = evalCurtainStrip(idx, p, pixel, pxScale, newUV, after);
        float perpScale = 0.970296;
        float distLeft = fracU * bw * perpScale;
        float distRight = (1.0 - fracU) * bw * perpScale;
        if (distLeft < 1.0 && idx > 0.0) {
            vec4 cNbr = evalCurtainStrip(idx - 1.0, p, pixel, pxScale, newUV, after);
            outColor = mix(cNbr, c0, smoothstep(-0.75, 0.75, distLeft));
        } else if (distRight < 1.0 && idx < 8.0) {
            vec4 cNbr = evalCurtainStrip(idx + 1.0, p, pixel, pxScale, newUV, after);
            outColor = mix(cNbr, c0, smoothstep(-0.75, 0.75, distRight));
        } else {
            outColor = c0;
        }
    } else if (u_effectKind == 8) {
        // Staggered 3-layer frosted bubble bloom from an asymmetric focal point
        // accompanied by floating specular mini-bubbles that pop into fading rings.
        vec2 originNorm = length(u_origin - vec2(0.5, 0.5)) < 0.001 ? vec2(0.17, 0.82) : u_origin;
        vec2 origin = originNorm * u_resolution;
        float maxR = max(length(max(origin, u_resolution - origin)) + 6.0 * pxScale, 1.0);
        float dist = length(pixel - origin);

        float gap = 0.11;
        float dur = 1.0 - 2.0 * gap;
        float p0 = easeInOutCubic(p / dur);
        float p1 = easeInOutCubic((p - gap) / dur);
        float p2 = easeInOutCubic((p - 2.0 * gap) / dur);

        float r0 = p0 * maxR;
        float r1 = p1 * maxR;
        float r2 = p2 * maxR;
        float aa = max(1.0, 1.15 * pxScale);

        float cov0 = (1.0 - smoothstep(-aa, aa, dist - r0)) * step(0.0005, p0);
        float cov1 = (1.0 - smoothstep(-aa, aa, dist - r1)) * step(0.0005, p1);
        float cov2 = (1.0 - smoothstep(-aa, aa, dist - r2)) * step(0.0005, p2);

        float band0 = clamp(cov0 * (1.0 - cov1), 0.0, 1.0);
        float band1 = clamp(cov1 * (1.0 - cov2), 0.0, 1.0);

        vec4 base = before;
        if (band0 > 0.001) {
            vec4 frostOld = sampleFrosted(u_oldSource, u_oldUvSource, u_oldMode, oldUV, u_oldRect.zw, pxScale);
            vec3 tinted0 = mix(frostOld.rgb, vec3(0.95, 0.97, 1.0), 0.14);
            base = mix(base, vec4(tinted0, 1.0), band0 * 0.84);
        }
        if (band1 > 0.001) {
            vec4 frostNew = sampleFrosted(u_newSource, u_newUvSource, u_newMode, newUV, u_newRect.zw, pxScale);
            vec3 tinted1 = mix(frostNew.rgb, vec3(1.0, 0.98, 0.99), 0.22);
            base = mix(base, vec4(tinted1, 1.0), band1);
        }

        outColor = mix(base, after, cov2);

        float rim0 = smoothstep(2.2 * pxScale, 0.0, abs(dist - r0)) * step(0.001, p0) * step(p0, 0.999);
        float rim1 = smoothstep(2.2 * pxScale, 0.0, abs(dist - r1)) * step(0.001, p1) * step(p1, 0.999);
        float rim2 = smoothstep(2.4 * pxScale, 0.0, abs(dist - r2)) * step(0.001, p2) * step(p2, 0.999);
        float rim = max(max(rim0 * 0.22, rim1 * 0.28), rim2 * 0.36);
        outColor.rgb = mix(outColor.rgb, vec3(1.0), rim);
        outColor.rgb = evalBubbleParticles(pixel, origin, maxR, p, outColor.rgb);
    } else if (u_effectKind == 9) {
        outColor = evalTileFlip(pixel, p, pxScale, oldUV, newUV, before, after);
    } else if (u_effectKind == 10) {
        outColor = evalTileSpin(pixel, p, pxScale, oldUV, newUV, before, after);
    } else if (u_effectKind == 11) {
        outColor = evalSliceSplit(pixel, p, pxScale, newUV, before, after);
    } else if (u_effectKind == 12) {
        outColor = evalCardToss(pixel, p, pxScale, before, after);
    } else if (u_effectKind == 13) {
        outColor = evalCameraIris(pixel, p, pxScale, before, after);
    }

    fragColor = outColor * u_opacity;
}
"#;

const KAWASE_DOWN_FRAG_BODY: &str = r#"
in vec2 v_uv;
out vec4 fragColor;

uniform sampler2D u_source;
uniform vec2 u_halfpixel;
uniform float u_offset;
uniform float u_opacity;

void main() {
    vec2 uv = v_uv;
    vec2 o = u_halfpixel * u_offset;
    vec4 sum = texture(u_source, uv) * 4.0;
    sum += texture(u_source, uv - o);
    sum += texture(u_source, uv + o);
    sum += texture(u_source, uv + vec2(o.x, -o.y));
    sum += texture(u_source, uv - vec2(o.x, -o.y));
    fragColor = (sum / 8.0) * u_opacity;
}
"#;

const KAWASE_UP_FRAG_BODY: &str = r#"
in vec2 v_uv;
out vec4 fragColor;

uniform sampler2D u_source;
uniform vec2 u_halfpixel;
uniform float u_offset;
uniform float u_saturation;
uniform float u_brightness;
uniform float u_opacity;

void main() {
    vec2 uv = v_uv;
    vec2 o = u_halfpixel * u_offset;
    vec4 sum = texture(u_source, uv + vec2(-o.x * 2.0, 0.0));
    sum += texture(u_source, uv + vec2(-o.x, o.y)) * 2.0;
    sum += texture(u_source, uv + vec2(0.0, o.y * 2.0));
    sum += texture(u_source, uv + vec2(o.x, o.y)) * 2.0;
    sum += texture(u_source, uv + vec2(o.x * 2.0, 0.0));
    sum += texture(u_source, uv + vec2(o.x, -o.y)) * 2.0;
    sum += texture(u_source, uv + vec2(0.0, -o.y * 2.0));
    sum += texture(u_source, uv + vec2(-o.x, -o.y)) * 2.0;
    vec4 col = sum / 12.0;
    if (u_saturation != 1.0 || u_brightness != 0.0) {
        float luma = dot(col.rgb, vec3(0.2126, 0.7152, 0.0722));
        col.rgb = mix(vec3(luma), col.rgb, u_saturation) + vec3(u_brightness);
        col.rgb = clamp(col.rgb, 0.0, 1.0);
    }
    fragColor = vec4(col.rgb, 1.0) * u_opacity;
}
"#;

pub struct TransitionProgram {
    pub program: glow::Program,
    pub u_transition_progress: Option<glow::UniformLocation>,
    pub u_effect_kind: Option<glow::UniformLocation>,
    pub u_resolution: Option<glow::UniformLocation>,
    pub u_old_rect: Option<glow::UniformLocation>,
    pub u_new_rect: Option<glow::UniformLocation>,
    pub u_origin: Option<glow::UniformLocation>,
    pub u_direction: Option<glow::UniformLocation>,
    pub u_wave: Option<glow::UniformLocation>,
    pub u_opacity: Option<glow::UniformLocation>,
    pub u_old_mode: Option<glow::UniformLocation>,
    pub u_new_mode: Option<glow::UniformLocation>,
    pub u_old_source: Option<glow::UniformLocation>,
    pub u_old_uv_source: Option<glow::UniformLocation>,
    pub u_new_source: Option<glow::UniformLocation>,
    pub u_new_uv_source: Option<glow::UniformLocation>,
}

pub struct KawaseDownProgram {
    pub program: glow::Program,
    pub u_source: Option<glow::UniformLocation>,
    pub u_halfpixel: Option<glow::UniformLocation>,
    pub u_offset: Option<glow::UniformLocation>,
    pub u_opacity: Option<glow::UniformLocation>,
}

pub struct KawaseUpProgram {
    pub program: glow::Program,
    pub u_source: Option<glow::UniformLocation>,
    pub u_halfpixel: Option<glow::UniformLocation>,
    pub u_offset: Option<glow::UniformLocation>,
    pub u_saturation: Option<glow::UniformLocation>,
    pub u_brightness: Option<glow::UniformLocation>,
    pub u_opacity: Option<glow::UniformLocation>,
}

pub struct SlotBlitProgram {
    pub program: glow::Program,
    pub u_mode: Option<glow::UniformLocation>,
    pub u_source: Option<glow::UniformLocation>,
    pub u_uv_source: Option<glow::UniformLocation>,
}

pub(crate) struct TransitionSource {
    pub primary: Option<glow::Texture>,
    pub secondary: Option<glow::Texture>,
    pub mode: i32,
    pub rect: [f32; 4],
}

pub struct ShaderPrograms {
    pub empty_vao: glow::VertexArray,
    pub transition: TransitionProgram,
    pub slot_blit: SlotBlitProgram,
    pub kawase_down: KawaseDownProgram,
    pub kawase_up: KawaseUpProgram,
}

impl ShaderPrograms {
    pub fn compile(gl: &glow::Context, is_gles: bool) -> Result<Self> {
        let header = if is_gles {
            "#version 300 es\nprecision highp float;\nprecision highp int;\n"
        } else {
            "#version 330 core\n"
        };

        let screen_vert = format!("{header}{SCREEN_QUAD_VERT_BODY}");
        let fbo_vert = format!("{header}{FBO_QUAD_VERT_BODY}");
        let trans_frag = format!("{header}{SAMPLE_SLOT_GLSL}{TRANSITION_FRAG_BODY}");
        let blit_frag = format!("{header}{SAMPLE_SLOT_GLSL}{SLOT_BLIT_FRAG_BODY}");
        let down_frag = format!("{header}{KAWASE_DOWN_FRAG_BODY}");
        let up_frag = format!("{header}{KAWASE_UP_FRAG_BODY}");

        let empty_vao = unsafe {
            gl.create_vertex_array().map_err(|e| GfxError::Gl {
                context: "create_vertex_array",
                detail: e,
            })?
        };

        let transition_prog = link_program(gl, &screen_vert, &trans_frag, "wallpaper-transition")?;
        let blit_prog = link_program(gl, &fbo_vert, &blit_frag, "slot-blit")?;
        let down_prog = link_program(gl, &fbo_vert, &down_frag, "kawase-down")?;
        let up_prog = link_program(gl, &fbo_vert, &up_frag, "kawase-up")?;

        unsafe {
            let transition = TransitionProgram {
                u_transition_progress: gl.get_uniform_location(transition_prog, "u_transitionProgress"),
                u_effect_kind: gl.get_uniform_location(transition_prog, "u_effectKind"),
                u_resolution: gl.get_uniform_location(transition_prog, "u_resolution"),
                u_old_rect: gl.get_uniform_location(transition_prog, "u_oldRect"),
                u_new_rect: gl.get_uniform_location(transition_prog, "u_newRect"),
                u_origin: gl.get_uniform_location(transition_prog, "u_origin"),
                u_direction: gl.get_uniform_location(transition_prog, "u_direction"),
                u_wave: gl.get_uniform_location(transition_prog, "u_wave"),
                u_opacity: gl.get_uniform_location(transition_prog, "u_opacity"),
                u_old_mode: gl.get_uniform_location(transition_prog, "u_oldMode"),
                u_new_mode: gl.get_uniform_location(transition_prog, "u_newMode"),
                u_old_source: gl.get_uniform_location(transition_prog, "u_oldSource"),
                u_old_uv_source: gl.get_uniform_location(transition_prog, "u_oldUvSource"),
                u_new_source: gl.get_uniform_location(transition_prog, "u_newSource"),
                u_new_uv_source: gl.get_uniform_location(transition_prog, "u_newUvSource"),
                program: transition_prog,
            };
            let slot_blit = SlotBlitProgram {
                u_mode: gl.get_uniform_location(blit_prog, "u_mode"),
                u_source: gl.get_uniform_location(blit_prog, "u_source"),
                u_uv_source: gl.get_uniform_location(blit_prog, "u_uvSource"),
                program: blit_prog,
            };
            let kawase_down = KawaseDownProgram {
                u_source: gl.get_uniform_location(down_prog, "u_source"),
                u_halfpixel: gl.get_uniform_location(down_prog, "u_halfpixel"),
                u_offset: gl.get_uniform_location(down_prog, "u_offset"),
                u_opacity: gl.get_uniform_location(down_prog, "u_opacity"),
                program: down_prog,
            };
            let kawase_up = KawaseUpProgram {
                u_source: gl.get_uniform_location(up_prog, "u_source"),
                u_halfpixel: gl.get_uniform_location(up_prog, "u_halfpixel"),
                u_offset: gl.get_uniform_location(up_prog, "u_offset"),
                u_saturation: gl.get_uniform_location(up_prog, "u_saturation"),
                u_brightness: gl.get_uniform_location(up_prog, "u_brightness"),
                u_opacity: gl.get_uniform_location(up_prog, "u_opacity"),
                program: up_prog,
            };

            Ok(Self {
                empty_vao,
                transition,
                slot_blit,
                kawase_down,
                kawase_up,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_transition(
        &self,
        gl: &glow::Context,
        target: Option<glow::Framebuffer>,
        size: (u32, u32),
        sources: [TransitionSource; 2],
        spec: TransitionSpec,
        progress: f32,
    ) {
        let [old, new] = sources;
        let [dx, dy] = spec.direction_vec();
        let p = &self.transition;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, target);
            gl.viewport(0, 0, size.0 as i32, size.1 as i32);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::BLEND);
            gl.use_program(Some(p.program));
            gl.bind_vertex_array(Some(self.empty_vao));

            gl.uniform_1_f32(p.u_transition_progress.as_ref(), progress);
            gl.uniform_1_i32(p.u_effect_kind.as_ref(), spec.effect.shader_kind());
            gl.uniform_2_f32(p.u_resolution.as_ref(), size.0 as f32, size.1 as f32);
            gl.uniform_4_f32_slice(p.u_old_rect.as_ref(), &old.rect);
            gl.uniform_4_f32_slice(p.u_new_rect.as_ref(), &new.rect);
            gl.uniform_2_f32(p.u_origin.as_ref(), spec.position[0], spec.position[1]);
            gl.uniform_2_f32(p.u_direction.as_ref(), dx, dy);
            gl.uniform_2_f32(p.u_wave.as_ref(), spec.wave[0], spec.wave[1]);
            gl.uniform_1_f32(p.u_opacity.as_ref(), 1.0);
            gl.uniform_1_i32(p.u_old_mode.as_ref(), old.mode);
            gl.uniform_1_i32(p.u_new_mode.as_ref(), new.mode);

            for (i, (uniform, texture)) in [
                (&p.u_old_source, old.primary),
                (&p.u_old_uv_source, old.secondary.or(old.primary)),
                (&p.u_new_source, new.primary),
                (&p.u_new_uv_source, new.secondary.or(new.primary)),
            ].into_iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, texture);
                gl.uniform_1_i32(uniform.as_ref(), i as i32);
            }
            gl.draw_arrays(glow::TRIANGLES, 0, 3);

            for unit in (0..4).rev() {
                gl.active_texture(glow::TEXTURE0 + unit);
                gl.bind_texture(glow::TEXTURE_2D, None);
            }
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_program(self.transition.program);
            gl.delete_program(self.slot_blit.program);
            gl.delete_program(self.kawase_down.program);
            gl.delete_program(self.kawase_up.program);
            gl.delete_vertex_array(self.empty_vao);
        }
    }
}

fn compile_shader(gl: &glow::Context, shader_type: u32, src: &str, stage: &'static str) -> Result<glow::Shader> {
    unsafe {
        let shader = gl.create_shader(shader_type).map_err(|e| GfxError::Gl {
            context: "create_shader",
            detail: e,
        })?;
        gl.shader_source(shader, src);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            return Err(GfxError::Shader { stage, log });
        }
        Ok(shader)
    }
}

pub(crate) fn link_program(
    gl: &glow::Context,
    vert_src: &str,
    frag_src: &str,
    stage: &'static str,
) -> Result<glow::Program> {
    unsafe {
        let vs = compile_shader(gl, glow::VERTEX_SHADER, vert_src, stage)?;
        let fs = match compile_shader(gl, glow::FRAGMENT_SHADER, frag_src, stage) {
            Ok(s) => s,
            Err(e) => {
                gl.delete_shader(vs);
                return Err(e);
            }
        };
        let prog = gl.create_program().map_err(|e| GfxError::Gl {
            context: "create_program",
            detail: e,
        })?;
        gl.attach_shader(prog, vs);
        gl.attach_shader(prog, fs);
        gl.link_program(prog);
        gl.detach_shader(prog, vs);
        gl.detach_shader(prog, fs);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(prog) {
            let log = gl.get_program_info_log(prog);
            gl.delete_program(prog);
            return Err(GfxError::Shader { stage, log });
        }
        Ok(prog)
    }
}

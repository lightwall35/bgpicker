#version 440

layout(location = 0) in vec2 qt_TexCoord0;
layout(location = 0) out vec4 fragColor;
layout(std140, binding = 0) uniform buf {
    mat4 qt_Matrix;
    float qt_Opacity;
    float transitionProgress;
    int effectKind;
    vec2 resolution;
    vec4 oldRect;
    vec4 newRect;
    vec2 origin;
    vec2 direction;
    vec2 wave;
};
layout(binding = 1) uniform sampler2D oldSource;
layout(binding = 2) uniform sampler2D newSource;

float easeInOutCubic(float t) {
    float x = clamp(t, 0.0, 1.0);
    return x < 0.5 ? 4.0 * x * x * x : 1.0 - pow(-2.0 * x + 2.0, 3.0) * 0.5;
}

float easeInOutQuart(float t) {
    float x = clamp(t, 0.0, 1.0);
    return x < 0.5 ? 8.0 * x * x * x * x : 1.0 - pow(-2.0 * x + 2.0, 4.0) * 0.5;
}

vec4 sampleFrosted(sampler2D tex, vec2 uv, vec2 rectSize, float pxScale) {
    vec2 r = (pxScale * 14.0) / max(rectSize, vec2(1.0));
    vec4 acc = texture(tex, clamp(uv, vec2(0.001), vec2(0.999))) * 0.16;
    acc += texture(tex, clamp(uv + vec2( 0.50,  0.15) * r, vec2(0.001), vec2(0.999))) * 0.10;
    acc += texture(tex, clamp(uv + vec2(-0.50, -0.15) * r, vec2(0.001), vec2(0.999))) * 0.10;
    acc += texture(tex, clamp(uv + vec2(-0.15,  0.50) * r, vec2(0.001), vec2(0.999))) * 0.10;
    acc += texture(tex, clamp(uv + vec2( 0.15, -0.50) * r, vec2(0.001), vec2(0.999))) * 0.10;
    acc += texture(tex, clamp(uv + vec2( 0.92, -0.38) * r, vec2(0.001), vec2(0.999))) * 0.08;
    acc += texture(tex, clamp(uv + vec2(-0.92,  0.38) * r, vec2(0.001), vec2(0.999))) * 0.08;
    acc += texture(tex, clamp(uv + vec2( 0.38,  0.92) * r, vec2(0.001), vec2(0.999))) * 0.08;
    acc += texture(tex, clamp(uv + vec2(-0.38, -0.92) * r, vec2(0.001), vec2(0.999))) * 0.08;
    acc += texture(tex, clamp(uv + vec2( 1.25,  0.75) * r, vec2(0.001), vec2(0.999))) * 0.03;
    acc += texture(tex, clamp(uv + vec2(-1.25, -0.75) * r, vec2(0.001), vec2(0.999))) * 0.03;
    acc += texture(tex, clamp(uv + vec2(-0.75,  1.25) * r, vec2(0.001), vec2(0.999))) * 0.03;
    acc += texture(tex, clamp(uv + vec2( 0.75, -1.25) * r, vec2(0.001), vec2(0.999))) * 0.03;
    return vec4(mix(acc.rgb, vec3(0.94, 0.96, 1.0), 0.24), 1.0);
}

vec4 evalCurtainStrip(float idx, float p, vec2 pixel, float pxScale, vec2 newUV, vec4 after) {
    bool goUp = mod(idx, 2.0) < 0.5;
    float pMain = easeInOutCubic((p - idx * 0.042) / 0.564);
    float pAcc = easeInOutCubic((p - 0.10 - idx * 0.042) / 0.564);
    float spanH = resolution.y + 6.0;
    float dyMain = goUp ? -(pMain * spanH) : (pMain * spanH);
    float topMain = dyMain - 1.0;
    float botMain = dyMain + resolution.y + 1.0;
    float covMain = smoothstep(-0.75, 0.75, pixel.y - topMain) * smoothstep(-0.75, 0.75, botMain - pixel.y);
    float dyAcc = goUp ? -(pAcc * spanH) : (pAcc * spanH);
    float topAcc = dyAcc - 1.0;
    float botAcc = dyAcc + resolution.y + 1.0;
    float covAcc = smoothstep(-0.75, 0.75, pixel.y - topAcc) * smoothstep(-0.75, 0.75, botAcc - pixel.y);
    vec2 shiftedOldUV = (vec2(pixel.x, pixel.y - dyMain) - oldRect.xy) / max(oldRect.zw, vec2(1.0));
    vec4 slidingBefore = texture(oldSource, clamp(shiftedOldUV, vec2(0.001), vec2(0.999)));
    float frostMask = clamp(covAcc * (1.0 - covMain), 0.0, 1.0);
    vec4 base = after;
    if (frostMask > 0.001) {
        vec4 frost = sampleFrosted(newSource, newUV, newRect.zw, pxScale);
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

void main() {
    vec2 pixel = qt_TexCoord0 * resolution;
    vec2 oldUV = (pixel - oldRect.xy) / max(oldRect.zw, vec2(1.0));
    vec2 newUV = (pixel - newRect.xy) / max(newRect.zw, vec2(1.0));
    vec4 before = texture(oldSource, oldUV);
    vec4 after = texture(newSource, newUV);
    float p = clamp(transitionProgress, 0.0, 1.0);
    if (p <= 0.0) {
        fragColor = before * qt_Opacity;
        return;
    }
    if (p >= 1.0) {
        fragColor = after * qt_Opacity;
        return;
    }

    vec4 outColor = mix(before, after, p);
    float pxScale = max(min(resolution.x, resolution.y) / 1080.0, 0.6);

    if (effectKind == 1 || effectKind == 2) {
        float span = max(dot(abs(direction), resolution), 1.0);
        float coordinate = dot(pixel - resolution * 0.5, direction) / span + 0.5;
        if (effectKind == 2) {
            vec2 tangent = vec2(-direction.y, direction.x);
            coordinate += sin(dot(pixel, tangent) / max(wave.x, 1.0) * 6.2831853) * wave.y / span;
        }
        float edge = 1.5 / span;
        // Extend the sweep beyond both edges so a wavy border enters/exits cleanly.
        float extra = effectKind == 2 ? wave.y / span : 0.0;
        float threshold = mix(-extra - edge, 1.0 + extra + edge, p);
        float mask = 1.0 - smoothstep(threshold - edge, threshold + edge, coordinate);
        outColor = mix(before, after, mask);
    } else if (effectKind == 3 || effectKind == 4) {
        vec2 center = origin * resolution;
        float radius = max(length(max(center, resolution - center)), 1.0);
        float distance = length(pixel - center) / radius;
        float edge = 1.5 / radius;
        float mask = effectKind == 3
            ? 1.0 - smoothstep(p - edge, p + edge, distance)
            : smoothstep(1.0 - p - edge, 1.0 - p + edge, distance);
        outColor = mix(before, after, mask);
    } else if (effectKind == 6) {
        float skew = 0.249328;
        float bh = max(resolution.y / 7.0, 1.0);
        float idx = clamp(floor(pixel.y / bh), 0.0, 6.0);
        bool fromLeft = mod(idx, 2.0) < 0.5;
        float slant = (pixel.y - idx * bh - bh * 0.5) * skew;
        float span = resolution.x + bh * skew + 4.0;
        float pAcc = easeInOutQuart((p - idx * 0.055) / 0.53);
        float pMain = easeInOutQuart((p - 0.14 - idx * 0.055) / 0.53);
        float edgeAcc = fromLeft
            ? (pAcc * span - bh * 0.5 * skew - 2.0 - slant)
            : (resolution.x - pAcc * span + bh * 0.5 * skew + 2.0 - slant);
        float edgeMain = fromLeft
            ? (pMain * span - bh * 0.5 * skew - 2.0 - slant)
            : (resolution.x - pMain * span + bh * 0.5 * skew + 2.0 - slant);
        float covAcc = fromLeft
            ? smoothstep(-0.75, 0.75, edgeAcc - pixel.x)
            : smoothstep(-0.75, 0.75, pixel.x - edgeAcc);
        float covMain = fromLeft
            ? smoothstep(-0.75, 0.75, edgeMain - pixel.x)
            : smoothstep(-0.75, 0.75, pixel.x - edgeMain);
        float frostMask = clamp(covAcc * (1.0 - covMain), 0.0, 1.0);
        vec4 base = before;
        if (frostMask > 0.001) {
            vec4 frost = sampleFrosted(oldSource, oldUV, oldRect.zw, pxScale);
            float rimAcc = smoothstep(2.0, 0.0, abs(pixel.x - edgeAcc)) * step(0.001, pAcc) * step(pAcc, 0.999);
            float rimMain = smoothstep(2.0, 0.0, abs(pixel.x - edgeMain)) * step(0.001, pMain) * step(pMain, 0.999);
            frost.rgb = mix(frost.rgb, vec3(1.0), 0.16 * max(rimAcc, rimMain));
            base = mix(before, frost, frostMask);
        }
        outColor = mix(base, after, covMain);
    } else if (effectKind == 7) {
        float skew = 0.249328;
        float u = pixel.x + (pixel.y - resolution.y * 0.5) * skew;
        float umin = -resolution.y * 0.5 * skew - 2.0;
        float umax = resolution.x + resolution.y * 0.5 * skew + 2.0;
        float bw = max((umax - umin) / 9.0, 1.0);
        float uNorm = clamp((u - umin) / bw, 0.0, 8.9999);
        float idx = floor(uNorm);
        float fracU = uNorm - idx;
        vec4 c0 = evalCurtainStrip(idx, p, pixel, pxScale, newUV, after);
        float distLeft = fracU * bw * 0.970296;
        float distRight = (1.0 - fracU) * bw * 0.970296;
        if (distLeft < 1.0 && idx > 0.0) {
            vec4 cNbr = evalCurtainStrip(idx - 1.0, p, pixel, pxScale, newUV, after);
            outColor = mix(cNbr, c0, smoothstep(-0.75, 0.75, distLeft));
        } else if (distRight < 1.0 && idx < 8.0) {
            vec4 cNbr = evalCurtainStrip(idx + 1.0, p, pixel, pxScale, newUV, after);
            outColor = mix(cNbr, c0, smoothstep(-0.75, 0.75, distRight));
        } else {
            outColor = c0;
        }
    }

    fragColor = outColor * qt_Opacity;
}

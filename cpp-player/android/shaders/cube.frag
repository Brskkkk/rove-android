#version 450
layout(set = 0, binding = 0) uniform sampler2D tex;
layout(location = 0) in vec3 fragNormal;
layout(location = 1) in vec4 fragColor;
layout(location = 2) in vec2 fragUv;
layout(location = 3) in vec4 fragVColor;
layout(location = 4) in float fragUseTex;
layout(location = 5) in float fragVcolMode;
layout(location = 0) out vec4 outColor;
void main() {
    vec4 base = fragColor;
    if (fragVcolMode > 1.5) {
        base.rgb = fragVColor.rgb;
        base.a *= fragVColor.a;
    } else if (fragVcolMode > 0.5) {
        base.rgb *= fragVColor.rgb;
        base.a *= fragVColor.a;
    }
    if (fragUseTex > 0.5) {
        vec4 t = texture(tex, fragUv);
        base.rgb *= t.rgb;
        base.a *= t.a;
    }
    vec3 n = normalize(fragNormal);
    float diffuse = max(dot(n, normalize(vec3(0.4, 0.8, 0.3))), 0.0);
    float shade = 0.55 + 0.45 * diffuse;
    outColor = vec4(base.rgb * shade, base.a);
}

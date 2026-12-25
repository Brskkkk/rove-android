#version 450
layout(location = 0) in vec3 inPosition;
layout(location = 1) in vec3 inNormal;
layout(location = 2) in vec2 inUv;
layout(location = 3) in vec4 inColor;
layout(push_constant) uniform Push {
    mat4 mvp;
    vec4 color;
    vec4 uvScaleOffset;
    float useTexture;
    float vcolMode;
    float pad[2];
} push;
layout(location = 0) out vec3 fragNormal;
layout(location = 1) out vec4 fragColor;
layout(location = 2) out vec2 fragUv;
layout(location = 3) out vec4 fragVColor;
layout(location = 4) out float fragUseTex;
layout(location = 5) out float fragVcolMode;
void main() {
    gl_Position = push.mvp * vec4(inPosition, 1.0);
    fragNormal = inNormal;
    fragColor = push.color;
    fragUv = inUv * push.uvScaleOffset.xy + push.uvScaleOffset.zw;
    fragVColor = inColor;
    fragUseTex = push.useTexture;
    fragVcolMode = push.vcolMode;
}

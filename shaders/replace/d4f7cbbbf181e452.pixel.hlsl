// d4f7cbbbf181e452, pixel: PS_TexturedDeferred (62941270), the four-layer ground material that draws the concrete
// road of the bridge decks, with its normal maps read at the level the render size calls for.
//
// Why: the title gives its material samplers a bias of log2(render / output) - 1 for its upscaler (word 12,
// crates/larp-gpu/src/sampler.rs), -1.58 at Quality. The grooves of this concrete are in the layers' normal
// maps, a few texels wide; at that bias they alias at a grazing view, and what a headlight makes of the aliased
// normals is curved rings on the road that move with the car. Ray Reconstruction keeps them, DLSS less so
// (#4431, #5267). A normal's highlight is not linear in it, so no upscaler averages that aliasing away as it does
// a colour's.
//
// Starting text: the translation (dxil-spirv, SPIRV-Cross; README "From a translation"), its bindings restored.
// Changed from it, all of it:
// - the four SampleGrad reads of the layers' normal maps (sampler 75) scale their gradients by gUnbiased, which
//   takes the title's bias back (unbiased_gradients, from the sizes in the frame's constants, so it follows the
//   upscaler's mode). Colour, masks and the tiled detail array keep the bias: with the detail array's taken back
//   and the normal maps' left, the rings stay;
// - the row offset of the user data is a 0 of the pixel's own, not the host's dword (USER_ZERO), which only the
//   interface on NVIDIA has;
// - UMul's high half (the ground texture feedback's division) is made of 16-bit parts (umul_wide).
//
// The sizes and the bias of sampler 75 on this program's draws, at 2560x1440 (one still view of the deck, each
// change of mode in the same run): Quality 1712 wide -1.58, Performance 1280 -2, native 2560 -1, the title's own
// upscaler 1706 -1.5 (0.09 of a level less than the formula). They changed together. Sizes that cannot be are
// taken as no bias.
//
// The host uses this file only where it is right (ROADS, crates/larp-gpu/src/shader_replace.rs): the view heap of
// 1,000,000 slots, whose fixed slots are constants here, and texture_sharpness sharp with no level bias by hand.
// Otherwise the translation draws the road. The interface matches the translation's, the code is not identical.
//
// Interface: b0 (16 dwords read), t252, t253, s0, both heaps directly indexed; writes the ground texture feedback
// as the translation does.

static uint _548;

struct _4805
{
    uint _m0;
    uint _m1;
};

static int _11512;
static float _11524;

ByteAddressBuffer _35 : register(t252, space1);
ByteAddressBuffer _39 : register(t253, space1);
cbuffer UserData : register(b0, space0)
{
    uint4 ud[4];
};

SamplerState _47 : register(s0, space0);

static float4 gl_FragCoord;
static float4 COLOR;
static float4 COLOR_1;
static float4 COLOR_2;
static float COLOR_3;
static float2 TEXCOORD_1;
static float TEXCOORD_15;
static float4 TEXCOORD;
static float3 TEXCOORD_2;
static float TEXCOORD_16;
static float3 TEXCOORD_3;
static float3 TEXCOORD_4;
static float3 TEXCOORD_5;
static float3 TEXCOORD_6;
static float3 TEXCOORD_7;
static float3 TEXCOORD_8;
static float2 TEXCOORD_10;
static float4 TEXCOORD_14;
static float4 SV_Target;
static float4 SV_Target_1;
static float4 SV_Target_2;
static float4 SV_Target_3;
static float2 SV_Target_4;

struct SPIRV_Cross_Input
{
    float4 gl_FragCoord : SV_Position;
    float4 clip : SV_ClipDistance0;
    float4 COLOR : COLOR0;
    float4 COLOR_1 : COLOR1;
    float4 COLOR_2 : COLOR2;
    float COLOR_3 : COLOR3;
    float2 TEXCOORD_1 : TEXCOORD1;
    float TEXCOORD_15 : TEXCOORD15;
    float4 TEXCOORD : TEXCOORD0;
    float3 TEXCOORD_2 : TEXCOORD2;
    float TEXCOORD_16 : TEXCOORD16;
    float3 TEXCOORD_3 : TEXCOORD3;
    float3 TEXCOORD_4 : TEXCOORD4;
    float3 TEXCOORD_5 : TEXCOORD5;
    float3 TEXCOORD_6 : TEXCOORD6;
    float3 TEXCOORD_7 : TEXCOORD7;
    float3 TEXCOORD_8 : TEXCOORD8;
    float2 TEXCOORD_10 : TEXCOORD10;
    float4 TEXCOORD_14 : TEXCOORD14;
};

struct SPIRV_Cross_Output
{
    float4 SV_Target : SV_Target0;
    float4 SV_Target_1 : SV_Target1;
    float4 SV_Target_2 : SV_Target2;
    float4 SV_Target_3 : SV_Target3;
    float2 SV_Target_4 : SV_Target4;
};

uint2 spvTextureSize(Texture2D<float4> Tex, uint Level, out uint Param)
{
    uint2 ret;
    Tex.GetDimensions(Level, ret.x, ret.y, Param);
    return ret;
}

uint spvPackHalf2x16(float2 value)
{
    uint2 Packed = f32tof16(value);
    return Packed.x | (Packed.y << 16);
}

float2 spvUnpackHalf2x16(uint value)
{
    return f16tof32(uint2(value & 0xffff, value >> 16));
}

uint spvBitfieldUExtract(uint Base, uint Offset, uint Count)
{
    uint Mask = Count == 32 ? 0xffffffff : ((int)(1u << (uint)Count) - 1);
    return (Base >> Offset) & Mask;
}

uint2 spvBitfieldUExtract(uint2 Base, uint Offset, uint Count)
{
    uint Mask = Count == 32 ? 0xffffffff : ((int)(1u << (uint)Count) - 1);
    return (Base >> Offset) & Mask;
}

uint3 spvBitfieldUExtract(uint3 Base, uint Offset, uint Count)
{
    uint Mask = Count == 32 ? 0xffffffff : ((int)(1u << (uint)Count) - 1);
    return (Base >> Offset) & Mask;
}

uint4 spvBitfieldUExtract(uint4 Base, uint Offset, uint Count)
{
    uint Mask = Count == 32 ? 0xffffffff : ((int)(1u << (uint)Count) - 1);
    return (Base >> Offset) & Mask;
}

int spvBitfieldSExtract(int Base, int Offset, int Count)
{
    int Mask = Count == 32 ? -1 : ((int)(1u << (uint)Count) - 1);
    int Masked = (Base >> Offset) & Mask;
    int ExtendShift = (32 - Count) & 31;
    return (Masked << ExtendShift) >> ExtendShift;
}

int2 spvBitfieldSExtract(int2 Base, int Offset, int Count)
{
    int Mask = Count == 32 ? -1 : ((int)(1u << (uint)Count) - 1);
    int2 Masked = (Base >> Offset) & Mask;
    int ExtendShift = (32 - Count) & 31;
    return (Masked << ExtendShift) >> ExtendShift;
}

int3 spvBitfieldSExtract(int3 Base, int Offset, int Count)
{
    int Mask = Count == 32 ? -1 : ((int)(1u << (uint)Count) - 1);
    int3 Masked = (Base >> Offset) & Mask;
    int ExtendShift = (32 - Count) & 31;
    return (Masked << ExtendShift) >> ExtendShift;
}

int4 spvBitfieldSExtract(int4 Base, int Offset, int Count)
{
    int Mask = Count == 32 ? -1 : ((int)(1u << (uint)Count) - 1);
    int4 Masked = (Base >> Offset) & Mask;
    int ExtendShift = (32 - Count) & 31;
    return (Masked << ExtendShift) >> ExtendShift;
}

uint ByteAddressMask(uint index, uint stride)
{
    return index & (4294967295u / stride);
}

ByteAddressBuffer raw_at(uint i) { ByteAddressBuffer b = ResourceDescriptorHeap[i]; return b; }
Texture2D<float4> tex_at(uint i) { Texture2D<float4> t = ResourceDescriptorHeap[i]; return t; }
Texture2D<uint4> utex_at(uint i) { Texture2D<uint4> t = ResourceDescriptorHeap[i]; return t; }
Texture2DArray<float4> array_at(uint i) { Texture2DArray<float4> t = ResourceDescriptorHeap[i]; return t; }
void store_at(uint i, uint2 p, float4 v) { RWTexture2D<float4> t = ResourceDescriptorHeap[i]; t[p] = v; }
void umul_wide(uint a, uint b, out uint hi, out uint lo)
{
    uint al = a & 0xffffu, ah = a >> 16u, bl = b & 0xffffu, bh = b >> 16u;
    uint m = ah * bl + ((al * bl) >> 16u);
    uint n = al * bh + (m & 0xffffu);
    hi = ah * bh + (m >> 16u) + (n >> 16u);
    lo = a * b;
}
SamplerState sampler_at(uint i) { SamplerState s = SamplerDescriptorHeap[i]; return s; }

// What takes the title's upscaler bias of its material samplers, log2(render / output) - 1 and never below -2,
// back from a read with gradients: they are this much longer.
static float gUnbiased;
float unbiased_gradients(uint tables)
{
    uint e = _35.Load<uint>(((tables >> 5u) + 55u) * 4u);
    bool heap = int(e) < 0;
    uint slot = min(heap ? 606783u : e, 999999u);
    uint at = heap ? (e << 4u) : _39.Load<uint>(min(e, 2097151u) * 4u);
    float render = asfloat(raw_at(slot).Load<uint>(((at + 1996u) >> 2u) * 4u));
    float output = asfloat(raw_at(slot).Load<uint>(((at + 2012u) >> 2u) * 4u));
    bool sizes = render >= 1.0f && render <= 16384.0f && output >= 1.0f && output <= 16384.0f;
    return sizes ? clamp(2.0f * output / render, 1.0f, 4.0f) : 1.0f;
}

void frag_main()
{
    // 0 on every GPU, not known to the driver when it compiles: its rows of user data are then never stale (#2811).
    uint _89 = WaveReadLaneFirst(asuint(gl_FragCoord.w)) >> 31u;
    uint4 _94 = ud[2u + _89];
    uint _95 = _94.y;
    uint4 _100 = ud[3u + _89];
    uint _101 = _100.z;
    uint _107 = _94.x;
    gUnbiased = unbiased_gradients(_107);
    uint _108 = _107 >> 5u;
    uint _123 = ByteAddressMask(_108 + 86u, 4u);
    bool _128 = int(_35.Load<uint>(_123 * 4 + 0)) < int(0u);
    uint _133 = min((_128 ? 606783u : _35.Load<uint>(_123 * 4 + 0)), 999999u);
    uint _137 = min(_35.Load<uint>(_123 * 4 + 0), 2097151u);
    uint _143 = _128 ? (_35.Load<uint>(_123 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_137, 4u) * 4 + 0);
    uint _144 = 2147483584u - _143;
    uint _274 = _95 >> 5u;
    uint _275 = _274 << 2u;
    uint _279 = ByteAddressMask(_274 + 1u, 4u);
    bool _282 = int(_35.Load<uint>(_279 * 4 + 0)) < int(0u);
    uint _285 = min((_282 ? 606783u : _35.Load<uint>(_279 * 4 + 0)), 999999u);
    uint _287 = min(_35.Load<uint>(_279 * 4 + 0), 2097151u);
    uint _294 = (48u + (_282 ? (_35.Load<uint>(_279 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_287, 4u) * 4 + 0))) >> 2u;
    float3 _305 = asfloat(uint3(raw_at(_285).Load<uint>(_294 * 4 + 0), raw_at(_285).Load<uint>((_294 + 1u) * 4 + 0), raw_at(_285).Load<uint>((_294 + 2u) * 4 + 0)));
    uint _311 = ByteAddressMask(_274 + 8u, 4u);
    bool _314 = int(_35.Load<uint>(_311 * 4 + 0)) < int(0u);
    uint _318 = min((_314 ? 606783u : _35.Load<uint>(_311 * 4 + 0)), 999999u);
    uint _322 = ((_314 ? (_35.Load<uint>(_311 * 4 + 0) << 4u) : 0u) + 192u) >> 2u;
    float3 _332 = asfloat(uint3(raw_at(_318).Load<uint>(_322 * 4 + 0), raw_at(_318).Load<uint>((_322 + 1u) * 4 + 0), raw_at(_318).Load<uint>((_322 + 2u) * 4 + 0)));
    float _333 = _332.x;
    float _334 = _332.y;
    uint _336 = _94.z;
    uint _337 = _336 >> 5u;
    uint _341 = ByteAddressMask(_337 + 1u, 4u);
    bool _344 = int(_35.Load<uint>(_341 * 4 + 0)) < int(0u);
    uint _347 = _344 ? (_35.Load<uint>(_341 * 4 + 0) << 4u) : 0u;
    uint _348 = min((_344 ? 606783u : _35.Load<uint>(_341 * 4 + 0)), 999999u);
    uint _350 = _347 >> 2u;
    float4 _363 = asfloat(uint4(raw_at(_348).Load<uint>(_350 * 4 + 0), raw_at(_348).Load<uint>((_350 + 1u) * 4 + 0), raw_at(_348).Load<uint>((_350 + 2u) * 4 + 0), raw_at(_348).Load<uint>((_350 + 3u) * 4 + 0)));
    uint _369 = (_347 + 16u) >> 2u;
    float4 _382 = asfloat(uint4(raw_at(_348).Load<uint>(_369 * 4 + 0), raw_at(_348).Load<uint>((_369 + 1u) * 4 + 0), raw_at(_348).Load<uint>((_369 + 2u) * 4 + 0), raw_at(_348).Load<uint>((_369 + 3u) * 4 + 0)));
    float _389 = mad(_363.y, TEXCOORD.y, _363.w);
    float _392 = mad(_382.x, TEXCOORD.z, _382.z);
    float _395 = mad(_382.y, TEXCOORD.w, _382.w);
    uint _398 = (_347 + 144u) >> 2u;
    float2 _406 = asfloat(uint2(raw_at(_348).Load<uint>(_398 * 4 + 0), raw_at(_348).Load<uint>((_398 + 1u) * 4 + 0)));
    float _407 = _406.x;
    float _408 = _406.y;
    float _411 = mad(_363.x, TEXCOORD.x, _363.z);
    uint _414 = (_347 + 112u) >> 2u;
    float3 _424 = asfloat(uint3(raw_at(_348).Load<uint>(_414 * 4 + 0), raw_at(_348).Load<uint>((_414 + 1u) * 4 + 0), raw_at(_348).Load<uint>((_414 + 2u) * 4 + 0)));
    float _425 = _424.x;
    float _428 = _424.z;
    bool _429 = _425 == 2.0f;
    bool _431 = _425 == 1.0f;
    bool _441 = _428 == 2.0f;
    bool _444 = _428 == 1.0f;
    bool _447 = _407 == 2.0f;
    float _448 = _444 ? TEXCOORD.x : (_441 ? TEXCOORD.z : TEXCOORD_1.x);
    float _449 = _444 ? TEXCOORD.y : (_441 ? TEXCOORD.w : TEXCOORD_1.y);
    bool _450 = _407 == 1.0f;
    uint _455;
    if (asuint(_424.y) != 1065353216u)
    {
        _455 = 67u;
    }
    else
    {
        _455 = 64u;
    }
    precise float _459 = TEXCOORD_3.z - _332.z;
    precise float _462 = TEXCOORD_3.x - _333;
    precise float _465 = TEXCOORD_3.y - _334;
    precise float _466 = _462 - _305.x;
    precise float _467 = _465 - _305.y;
    precise float _469 = 0.001953125f * _466;
    float _471 = mad(-0.001953125f, _467, 1.0f);
    float4 _487 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 8u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).Sample(sampler_at(_455), float2(_431 ? TEXCOORD.x : (_429 ? TEXCOORD.z : TEXCOORD_1.x), _431 ? TEXCOORD.y : (_429 ? TEXCOORD.w : TEXCOORD_1.y)));
    float _489 = _487.x;
    float _490 = _487.y;
    float _491 = _487.z;
    uint _492 = _336 >> 5u;
    uint _496 = ByteAddressMask(_492 + 1u, 4u);
    bool _499 = int(_35.Load<uint>(_496 * 4 + 0)) < int(0u);
    uint _503 = min((_499 ? 606783u : _35.Load<uint>(_496 * 4 + 0)), 999999u);
    uint _506 = ((_499 ? (_35.Load<uint>(_496 * 4 + 0) << 4u) : 0u) + 48u) >> 2u;
    float4 _519 = asfloat(uint4(raw_at(_503).Load<uint>(_506 * 4 + 0), raw_at(_503).Load<uint>((_506 + 1u) * 4 + 0), raw_at(_503).Load<uint>((_506 + 2u) * 4 + 0), raw_at(_503).Load<uint>((_506 + 3u) * 4 + 0)));
    precise float _526 = 1.0f - COLOR_1.x;
    precise float _529 = _526 - COLOR_1.y;
    uint _530 = _95 >> 5u;
    uint _535 = ByteAddressMask(_530 + 10u, 4u);
    bool _538 = int(_35.Load<uint>(_535 * 4 + 0)) < int(0u);
    uint _542 = min((_538 ? 606783u : _35.Load<uint>(_535 * 4 + 0)), 999999u);
    uint _545 = ((_538 ? (_35.Load<uint>(_535 * 4 + 0) << 4u) : 0u) + 16u) >> 2u;
    float3 _553 = asfloat(uint3(raw_at(_542).Load<uint>(_545 * 4 + 0), _548, raw_at(_542).Load<uint>((_545 + 2u) * 4 + 0)));
    precise float _559 = _529 - COLOR_1.z;
    bool _563 = asuint(_553.z) != 0u;
    float _564 = float(_563);
    precise float _565 = _519.y * _564;
    precise float _566 = _519.x * _564;
    precise float _567 = _519.w * _564;
    precise float _568 = _519.z * _564;
    bool _569 = _563 && (0.0f < COLOR_3);
    float _570 = float(_569);
    precise float _571 = _570 * COLOR_3;
    precise float _572 = 1.0f - _489;
    precise float _573 = COLOR_1.y - _490;
    precise float _574 = COLOR_1.x - _489;
    precise float _575 = COLOR_1.z - _491;
    precise float _576 = _572 - _490;
    float _579 = mad(_573, COLOR_1.w, _490);
    float _580 = mad(_574, COLOR_1.w, _489);
    precise float _581 = _576 - _491;
    float _582 = clamp(_581, 0.0f, 1.0f);
    float _584 = mad(_575, COLOR_1.w, _491);
    precise float _585 = clamp(_559, 0.0f, 1.0f) - _582;
    float _588 = mad(_585, COLOR_1.w, _582);
    bool _596 = (0.00999999977648258209228515625f < mad(clamp(_584, 0.0f, 1.0f), _568, mad(clamp(_588, 0.0f, 1.0f), _567, mad(clamp(_580, 0.0f, 1.0f), _566, clamp(_579, 0.0f, 1.0f) * _565)))) || _569;
    float _600 = gl_FragCoord.w;
    float _4655;
    float _4656;
    float _4657;
    float _4658;
    float _4659;
    float _4660;
    float _4661;
    float _4662;
    float _4663;
    float _4664;
    float _4665;
    if (!_596)
    {
        _4655 = 0.0f;
        _4656 = 0.0f;
        _4657 = 0.0f;
        _4658 = 0.0f;
        _4659 = 0.0f;
        _4660 = 0.0f;
        _4661 = 0.0f;
        _4662 = 0.0f;
        _4663 = 0.0f;
        _4664 = 0.0f;
        _4665 = 0.0f;
    }
    else
    {
        precise float _619 = TEXCOORD_2.y * TEXCOORD_2.y;
        precise float _622 = 8.0f * _471;
        precise float _624 = 8.0f * _469;
        float _635 = rsqrt(max(mad(TEXCOORD_2.z, TEXCOORD_2.z, mad(TEXCOORD_2.x, TEXCOORD_2.x, _619)), 1.1754943508222875079687365372222e-38f));
        uint _636 = _95 >> 5u;
        uint _640 = ByteAddressMask(_636 + 1u, 4u);
        bool _643 = int(_35.Load<uint>(_640 * 4 + 0)) < int(0u);
        uint _646 = min((_643 ? 606783u : _35.Load<uint>(_640 * 4 + 0)), 999999u);
        uint _648 = min(_35.Load<uint>(_640 * 4 + 0), 2097151u);
        uint _653 = _643 ? (_35.Load<uint>(_640 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_648, 4u) * 4 + 0);
        uint _656 = (320u + _653) >> 2u;
        float2 _663 = asfloat(uint2(raw_at(_646).Load<uint>(_656 * 4 + 0), raw_at(_646).Load<uint>((_656 + 1u) * 4 + 0)));
        uint _665 = asuint(_663.x);
        uint _667 = asuint(_663.y);
        uint _670 = (340u + _653) >> 2u;
        float3 _677 = asfloat(uint3(raw_at(_646).Load<uint>(_670 * 4 + 0), _548, raw_at(_646).Load<uint>((_670 + 2u) * 4 + 0)));
        precise float _680 = _635 * TEXCOORD_2.z;
        precise float _681 = _635 * TEXCOORD_2.x;
        precise float _682 = _635 * TEXCOORD_2.y;
        precise float _684 = 0.699999988079071044921875f - abs(_680);
        float _2583;
        float _2584;
        float _2585;
        float _2586;
        float _2587;
        float _2588;
        float _2589;
        float _2590;
        float _2591;
        float _2592;
        if (!(0.0f < _684))
        {
            _2583 = 0.0f;
            _2584 = 0.0f;
            _2585 = 0.0f;
            _2586 = 0.0f;
            _2587 = 0.0f;
            _2588 = 1.0f;
            _2589 = 0.0f;
            _2590 = 0.0f;
            _2591 = 0.0f;
            _2592 = 0.0f;
        }
        else
        {
            float _693 = asfloat(2147483647u & asuint(_680));
            precise float _694 = 0.300000011920928955078125f + _693;
            precise float _699 = 12.0f * log2(abs(_681));
            precise float _701 = 12.0f * log2(_693);
            float _702 = exp2(_699);
            precise float _703 = 12.0f * log2(abs(_682));
            float _705 = exp2(_703);
            precise float _706 = _702 * _684;
            bool _707 = _684 == 0.0f;
            float _708 = _707 ? 0.0f : _706;
            precise float _709 = exp2(_701) * _694;
            float _711 = (_694 == 0.0f) ? 0.0f : _709;
            precise float _712 = _705 + _702;
            precise float _713 = _705 * _684;
            float _714 = _707 ? 0.0f : _713;
            precise float _716 = 1.0f / mad(_712, _684, _711);
            precise float _717 = _708 * _716;
            float _719 = (_708 == 0.0f) ? 0.0f : _717;
            precise float _720 = _714 * _716;
            float _722 = (_714 == 0.0f) ? 0.0f : _720;
            precise float _723 = _711 * _716;
            float _725 = (_711 == 0.0f) ? 0.0f : _723;
            float _752;
            float _753;
            float _754;
            if (!(1u == ((uint(0.25f <= _722) + uint(0.25f <= _719)) + uint(0.25f <= _725))))
            {
                _752 = _725;
                _753 = _722;
                _754 = _719;
            }
            else
            {
                float _739 = max(0.0f, max(max(_719, _722), _725));
                bool _740 = _739 == _725;
                bool _741 = _739 == _722;
                bool _742 = _739 == _719;
                _752 = (_742 || _741) ? 0.0f : (_740 ? 1.0f : _725);
                _753 = _742 ? 0.0f : (_741 ? 1.0f : (_740 ? 0.0f : _722));
                _754 = _742 ? 1.0f : ((_741 || _740) ? 0.0f : _719);
            }
            precise float _755 = _459 - _305.z;
            precise float _756 = 0.001953125f * _755;
            precise float _757 = (-0.000244140625f) + _469;
            precise float _759 = (-0.000244140625f) + _471;
            precise float _760 = 0.000244140625f + _469;
            precise float _762 = 0.000244140625f + _471;
            uint _764 = min((_667 & 134217727u), 606782u);
            float4 _769 = tex_at(_764).SampleLevel(_47, float2(_757, _759), 1.0f);
            float4 _775 = tex_at(_764).SampleLevel(_47, float2(_760, _759), 1.0f);
            uint _782 = min((_665 & 134217727u), 606782u);
            float4 _786 = tex_at(_782).SampleLevel(_47, float2(_760, _759), 0.0f);
            float _788 = _786.x;
            float _789 = _786.y;
            float _790 = _786.z;
            float4 _791 = tex_at(_764).SampleLevel(_47, float2(_760, _762), 1.0f);
            float4 _797 = tex_at(_782).SampleLevel(_47, float2(_760, _762), 0.0f);
            float _799 = _797.x;
            float _800 = _797.y;
            float _801 = _797.z;
            float4 _802 = tex_at(_764).SampleLevel(_47, float2(_757, _762), 1.0f);
            float4 _808 = tex_at(_782).SampleLevel(_47, float2(_757, _762), 0.0f);
            float _810 = _808.x;
            float _811 = _808.y;
            float _812 = _808.z;
            float4 _813 = tex_at(_782).SampleLevel(_47, float2(_757, _759), 0.0f);
            float _815 = _813.x;
            float _816 = _813.y;
            float _817 = _813.z;
            precise float _818 = 255.0f * _769.x;
            precise float _820 = 255.0f * _769.w;
            precise float _821 = 255.0f * _775.x;
            precise float _822 = 255.0f * _775.y;
            precise float _823 = 1.0f - _789;
            uint _824 = uint(_818);
            precise float _825 = 255.0f * _769.y;
            uint _826 = uint(_821);
            precise float _827 = 255.0f * _769.z;
            precise float _828 = 255.0f * _775.w;
            precise float _829 = 255.0f * _775.z;
            precise float _830 = 255.0f * _791.x;
            precise float _831 = 255.0f * _791.y;
            precise float _832 = 255.0f * _791.z;
            uint _833 = uint(_827);
            precise float _835 = 1.0f - _800;
            precise float _836 = _800 - _811;
            uint _837 = uint(_825);
            uint _838 = uint(_822);
            precise float _839 = _823 - _788;
            precise float _840 = 255.0f * _791.w;
            precise float _841 = 255.0f * _802.x;
            precise float _842 = 255.0f * _802.y;
            precise float _843 = 255.0f * _802.z;
            precise float _844 = 255.0f * _802.w;
            precise float _845 = 1.0f - _811;
            precise float _846 = _788 - _815;
            uint _847 = uint(_829);
            precise float _848 = _839 - _790;
            precise float _851 = _790 - _817;
            precise float _852 = _789 - _816;
            uint _853 = uint(_841);
            precise float _854 = _845 - _810;
            precise float _856 = _835 - _799;
            precise float _857 = _799 - _810;
            precise float _858 = _854 - _812;
            float _859 = clamp(_858, 0.0f, 1.0f);
            float _860 = float(_837 == _838);
            precise float _863 = _856 - _801;
            precise float _865 = _801 - _812;
            precise float _866 = _811 - _816;
            float _867 = float(_833 == _847);
            precise float _869 = _811 - mad(_860, _852, _816);
            precise float _870 = _810 - _815;
            float _871 = float(_824 == _826);
            float _874 = float(_824);
            uint _875 = uint(_842);
            precise float _876 = _810 - mad(_871, _846, _815);
            precise float _877 = _812 - mad(_867, _851, _817);
            precise float _878 = float(_826) - _874;
            precise float _879 = _812 - _817;
            float _880 = float(_824 == _853);
            precise float _881 = _880 * _870;
            float _883 = float(_837);
            precise float _886 = (-0.0f) - _881;
            precise float _889 = _871 * _846;
            precise float _890 = float(_838) - _883;
            uint _891 = uint(_843);
            uint _893 = uint(_830);
            float _895 = float(_837 == _875);
            precise float _896 = _895 * _866;
            uint _898 = uint(_828);
            uint _899 = uint(_844);
            precise float _900 = clamp(_863, 0.0f, 1.0f) - _859;
            precise float _901 = (-0.0f) - _896;
            precise float _903 = _860 * _852;
            float _904 = float(_833);
            precise float _908 = float(_847) - _904;
            float _913 = float(_833 == _891);
            precise float _914 = _913 * _879;
            float _915 = frac(mad(2048.0f, _469, -0.5f));
            float _917 = (_915 >= 1.0f) ? 0.999999940395355224609375f : _915;
            precise float _920 = (-0.0f) - _914;
            precise float _922 = 1.0f - _816;
            precise float _924 = _867 * _851;
            float _926 = float(_891);
            precise float _927 = _922 - _815;
            float _928 = float(_853);
            precise float _930 = _927 - _817;
            float _931 = clamp(_930, 0.0f, 1.0f);
            precise float _932 = float(_893) - _928;
            precise float _933 = clamp(_848, 0.0f, 1.0f) - _931;
            float _934 = float(_853 == _893);
            uint _936 = uint(_831);
            precise float _938 = _917 * _889;
            float _941 = float(_875);
            precise float _942 = (-0.0f) - _938;
            precise float _944 = _917 * _924;
            precise float _945 = float(_936) - _941;
            float _946 = float(_875 == _936);
            uint _949 = uint(_832);
            uint _950 = _824 << 7u;
            uint _952 = _95 >> 5u;
            uint _956 = ByteAddressMask(_952 + 7u, 4u);
            bool _959 = int(_35.Load<uint>(_956 * 4 + 0)) < int(0u);
            uint _962 = min(_35.Load<uint>(_956 * 4 + 0), 2097151u);
            uint _967 = _959 ? (_35.Load<uint>(_956 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_962, 4u) * 4 + 0);
            uint _968 = 2147483584u - _967;
            uint _970 = min((_959 ? 606783u : _35.Load<uint>(_956 * 4 + 0)), 999999u);
            uint _973 = (min(_950, _968) + _967) >> 2u;
            float4 _986 = asfloat(uint4(raw_at(_970).Load<uint>(_973 * 4 + 0), raw_at(_970).Load<uint>((_973 + 1u) * 4 + 0), raw_at(_970).Load<uint>((_973 + 2u) * 4 + 0), raw_at(_970).Load<uint>((_973 + 3u) * 4 + 0)));
            uint _999 = asuint(asfloat(raw_at(_970).Load<uint>(((min((_950 + 120u), _968) + _967) >> 2u) * 4 + 0)));
            precise float _1010 = float(_949) - _926;
            float _1011 = float(_891 == _949);
            precise float _1014 = _917 * _903;
            uint _1015 = uint(_820);
            uint _1016 = uint(_840);
            precise float _1018 = (-0.0f) - _1014;
            precise float _1020 = (-0.0f) - _944;
            uint _1025 = (min((_950 + 32u), _968) + _967) >> 2u;
            float3 _1035 = asfloat(uint3(raw_at(_970).Load<uint>(_1025 * 4 + 0), raw_at(_970).Load<uint>((_1025 + 1u) * 4 + 0), raw_at(_970).Load<uint>((_1025 + 2u) * 4 + 0)));
            float _1042 = float(_899);
            precise float _1045 = float(_1016) - _1042;
            float _1047 = float(_899 == _1016);
            float _1049 = float(_1015 == _898);
            bool _1053 = (0.0f < _754) || (0.0f > _754);
            precise float _1055 = _859 - mad(_1049, _933, _931);
            precise float _1056 = _859 - _931;
            float _1058 = float(_1015);
            precise float _1062 = float(_898) - _1058;
            float _1064 = float(_1015 == _899);
            precise float _1065 = _1064 * _1056;
            float _1066 = frac(mad(2048.0f, _471, -0.5f));
            float _1068 = (_1066 >= 1.0f) ? 0.999999940395355224609375f : _1066;
            precise float _1070 = (-0.0f) - _1065;
            precise float _1072 = _1049 * _933;
            precise float _1074 = _917 * _1072;
            precise float _1082 = (-0.0f) - _1074;
            bool _1096 = 1.0f == asfloat(raw_at(_970).Load<uint>(((min((_950 + 16u), _968) + _967) >> 2u) * 4 + 0));
            float _1100 = mad(_1096 ? _986.x : 64.0f, _469, _1096 ? _986.z : 0.0f);
            float _1101 = _1096 ? _986.y : 64.0f;
            float _1102 = _1096 ? _986.w : 0.0f;
            float _1103 = mad(_1101, _756, _1102);
            float _1121;
            float _1122;
            float _1123;
            if (!_1053)
            {
                _1121 = 0.0f;
                _1122 = 0.0f;
                _1123 = 0.0f;
            }
            else
            {
                float4 _1113 = tex_at(NonUniformResourceIndex(min((_999 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1101, _471, _1102), _1103));
                precise float _1119 = _1113.z * _754;
                _1121 = _1119;
                _1122 = _1113.w * _754;
                _1123 = _1113.y * _754;
            }
            bool _1126 = (0.0f < _753) || (0.0f > _753);
            float _1143;
            float _1144;
            float _1145;
            if (!_1126)
            {
                _1143 = _1121;
                _1144 = _1122;
                _1145 = _1123;
            }
            else
            {
                float4 _1135 = tex_at(NonUniformResourceIndex(min((_999 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1100, _1103));
                _1143 = mad(_1135.z, _753, _1121);
                _1144 = mad(_1135.w, _753, _1122);
                _1145 = mad(_1135.y, _753, _1123);
            }
            precise float _1146 = _1143 - _1035.y;
            precise float _1147 = _1146 * _1035.x;
            uint _1148 = _837 << 7u;
            uint _1150 = _95 >> 5u;
            uint _1154 = ByteAddressMask(_1150 + 7u, 4u);
            bool _1157 = int(_35.Load<uint>(_1154 * 4 + 0)) < int(0u);
            uint _1160 = min(_35.Load<uint>(_1154 * 4 + 0), 2097151u);
            uint _1165 = _1157 ? (_35.Load<uint>(_1154 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_1160, 4u) * 4 + 0);
            uint _1166 = 2147483584u - _1165;
            uint _1168 = min((_1157 ? 606783u : _35.Load<uint>(_1154 * 4 + 0)), 999999u);
            uint _1177 = (min(_1148, _1166) + _1165) >> 2u;
            float4 _1190 = asfloat(uint4(raw_at(_1168).Load<uint>(_1177 * 4 + 0), raw_at(_1168).Load<uint>((_1177 + 1u) * 4 + 0), raw_at(_1168).Load<uint>((_1177 + 2u) * 4 + 0), raw_at(_1168).Load<uint>((_1177 + 3u) * 4 + 0)));
            uint _1202 = asuint(asfloat(raw_at(_1168).Load<uint>(((min((_1148 + 120u), _1166) + _1165) >> 2u) * 4 + 0)));
            uint _1206 = (min((_1148 + 32u), _1166) + _1165) >> 2u;
            float3 _1216 = asfloat(uint3(raw_at(_1168).Load<uint>(_1206 * 4 + 0), raw_at(_1168).Load<uint>((_1206 + 1u) * 4 + 0), raw_at(_1168).Load<uint>((_1206 + 2u) * 4 + 0)));
            bool _1220 = 1.0f == asfloat(raw_at(_1168).Load<uint>(((min((_1148 + 16u), _1166) + _1165) >> 2u) * 4 + 0));
            float _1223 = mad(_1220 ? _1190.x : 64.0f, _469, _1220 ? _1190.z : 0.0f);
            float _1224 = _1220 ? _1190.y : 64.0f;
            float _1225 = _1220 ? _1190.w : 0.0f;
            float _1226 = mad(_1224, _756, _1225);
            float _1244;
            float _1245;
            float _1246;
            if (!_1053)
            {
                _1244 = 0.0f;
                _1245 = 0.0f;
                _1246 = 0.0f;
            }
            else
            {
                float4 _1236 = tex_at(NonUniformResourceIndex(min((_1202 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1224, _471, _1225), _1226));
                precise float _1242 = _1236.z * _754;
                _1244 = _1242;
                _1245 = _1236.w * _754;
                _1246 = _1236.y * _754;
            }
            float _1263;
            float _1264;
            float _1265;
            if (!_1126)
            {
                _1263 = _1244;
                _1264 = _1245;
                _1265 = _1246;
            }
            else
            {
                float4 _1255 = tex_at(NonUniformResourceIndex(min((_1202 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1223, _1226));
                _1263 = mad(_1255.z, _753, _1244);
                _1264 = mad(_1255.w, _753, _1245);
                _1265 = mad(_1255.y, _753, _1246);
            }
            precise float _1266 = _1263 - _1216.y;
            precise float _1267 = _1266 * _1216.x;
            uint _1268 = _833 << 7u;
            uint _1270 = _95 >> 5u;
            uint _1274 = ByteAddressMask(_1270 + 7u, 4u);
            bool _1277 = int(_35.Load<uint>(_1274 * 4 + 0)) < int(0u);
            uint _1280 = min(_35.Load<uint>(_1274 * 4 + 0), 2097151u);
            uint _1285 = _1277 ? (_35.Load<uint>(_1274 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_1280, 4u) * 4 + 0);
            uint _1286 = 2147483584u - _1285;
            uint _1288 = min((_1277 ? 606783u : _35.Load<uint>(_1274 * 4 + 0)), 999999u);
            uint _1297 = (min(_1268, _1286) + _1285) >> 2u;
            float4 _1310 = asfloat(uint4(raw_at(_1288).Load<uint>(_1297 * 4 + 0), raw_at(_1288).Load<uint>((_1297 + 1u) * 4 + 0), raw_at(_1288).Load<uint>((_1297 + 2u) * 4 + 0), raw_at(_1288).Load<uint>((_1297 + 3u) * 4 + 0)));
            uint _1322 = asuint(asfloat(raw_at(_1288).Load<uint>(((min((_1268 + 120u), _1286) + _1285) >> 2u) * 4 + 0)));
            uint _1326 = (min((_1268 + 32u), _1286) + _1285) >> 2u;
            float3 _1336 = asfloat(uint3(raw_at(_1288).Load<uint>(_1326 * 4 + 0), raw_at(_1288).Load<uint>((_1326 + 1u) * 4 + 0), raw_at(_1288).Load<uint>((_1326 + 2u) * 4 + 0)));
            bool _1340 = 1.0f == asfloat(raw_at(_1288).Load<uint>(((min((_1268 + 16u), _1286) + _1285) >> 2u) * 4 + 0));
            float _1341 = _1340 ? _1310.y : 64.0f;
            float _1342 = _1340 ? _1310.w : 0.0f;
            float _1343 = mad(_1341, _756, _1342);
            float _1346 = mad(_1340 ? _1310.x : 64.0f, _469, _1340 ? _1310.z : 0.0f);
            float _1364;
            float _1365;
            float _1366;
            if (!_1053)
            {
                _1364 = 0.0f;
                _1365 = 0.0f;
                _1366 = 0.0f;
            }
            else
            {
                float4 _1356 = tex_at(NonUniformResourceIndex(min((_1322 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1341, _471, _1342), _1343));
                precise float _1362 = _1356.z * _754;
                _1364 = _1362;
                _1365 = _1356.w * _754;
                _1366 = _1356.y * _754;
            }
            float _1383;
            float _1384;
            float _1385;
            if (!_1126)
            {
                _1383 = _1364;
                _1384 = _1365;
                _1385 = _1366;
            }
            else
            {
                float4 _1375 = tex_at(NonUniformResourceIndex(min((_1322 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1346, _1343));
                _1383 = mad(_1375.z, _753, _1364);
                _1384 = mad(_1375.w, _753, _1365);
                _1385 = mad(_1375.y, _753, _1366);
            }
            precise float _1386 = _1383 - _1336.y;
            precise float _1387 = _1386 * _1336.x;
            uint _1388 = _1015 << 7u;
            uint _1390 = _95 >> 5u;
            uint _1394 = ByteAddressMask(_1390 + 7u, 4u);
            bool _1397 = int(_35.Load<uint>(_1394 * 4 + 0)) < int(0u);
            uint _1400 = min(_35.Load<uint>(_1394 * 4 + 0), 2097151u);
            uint _1405 = _1397 ? (_35.Load<uint>(_1394 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_1400, 4u) * 4 + 0);
            uint _1406 = 2147483584u - _1405;
            uint _1408 = min((_1397 ? 606783u : _35.Load<uint>(_1394 * 4 + 0)), 999999u);
            uint _1417 = (min(_1388, _1406) + _1405) >> 2u;
            float4 _1430 = asfloat(uint4(raw_at(_1408).Load<uint>(_1417 * 4 + 0), raw_at(_1408).Load<uint>((_1417 + 1u) * 4 + 0), raw_at(_1408).Load<uint>((_1417 + 2u) * 4 + 0), raw_at(_1408).Load<uint>((_1417 + 3u) * 4 + 0)));
            uint _1442 = asuint(asfloat(raw_at(_1408).Load<uint>(((min((_1388 + 120u), _1406) + _1405) >> 2u) * 4 + 0)));
            uint _1446 = (min((_1388 + 32u), _1406) + _1405) >> 2u;
            float3 _1456 = asfloat(uint3(raw_at(_1408).Load<uint>(_1446 * 4 + 0), raw_at(_1408).Load<uint>((_1446 + 1u) * 4 + 0), raw_at(_1408).Load<uint>((_1446 + 2u) * 4 + 0)));
            bool _1460 = 1.0f == asfloat(raw_at(_1408).Load<uint>(((min((_1388 + 16u), _1406) + _1405) >> 2u) * 4 + 0));
            float _1463 = mad(_1460 ? _1430.x : 64.0f, _469, _1460 ? _1430.z : 0.0f);
            float _1464 = _1460 ? _1430.y : 64.0f;
            float _1465 = _1460 ? _1430.w : 0.0f;
            float _1466 = mad(_1464, _756, _1465);
            float _1484;
            float _1485;
            float _1486;
            if (!_1053)
            {
                _1484 = 0.0f;
                _1485 = 0.0f;
                _1486 = 0.0f;
            }
            else
            {
                float4 _1476 = tex_at(NonUniformResourceIndex(min((_1442 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1464, _471, _1465), _1466));
                precise float _1482 = _1476.z * _754;
                _1484 = _1482;
                _1485 = _1476.w * _754;
                _1486 = _1476.y * _754;
            }
            float _1503;
            float _1504;
            float _1505;
            if (!_1126)
            {
                _1503 = _1484;
                _1504 = _1485;
                _1505 = _1486;
            }
            else
            {
                float4 _1495 = tex_at(NonUniformResourceIndex(min((_1442 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1463, _1466));
                _1503 = mad(_1495.z, _753, _1484);
                _1504 = mad(_1495.w, _753, _1485);
                _1505 = mad(_1495.y, _753, _1486);
            }
            precise float _1509 = _1503 - _1456.y;
            precise float _1510 = max(0.00999999977648258209228515625f, _1147) * mad(mad(mad(float(uint(mad(_871, _878, _874)) == uint(mad(_934, _932, _928))), mad(_934, _857, _876), mad(_871, _846, _886)), _917, mad(_880, _870, _942)), _1068, mad(_917, _889, _815));
            float _1511 = clamp(_1510, 0.0f, 1.0f);
            precise float _1512 = max(0.00999999977648258209228515625f, _1267) * mad(mad(mad(float(uint(mad(_860, _890, _883)) == uint(mad(_946, _945, _941))), mad(_946, _836, _869), mad(_860, _852, _901)), _917, mad(_895, _866, _1018)), _1068, mad(_917, _903, _816));
            float _1513 = clamp(_1512, 0.0f, 1.0f);
            precise float _1514 = max(0.00999999977648258209228515625f, _1387) * mad(mad(mad(float(uint(mad(_867, _908, _904)) == uint(mad(_1011, _1010, _926))), mad(_1011, _865, _877), mad(_867, _851, _920)), _917, mad(_913, _879, _1020)), _1068, mad(_917, _924, _817));
            float _1515 = clamp(_1514, 0.0f, 1.0f);
            precise float _1516 = (-0.20000000298023223876953125f) + _1035.z;
            precise float _1518 = (-0.20000000298023223876953125f) + _1216.z;
            precise float _1519 = (-0.20000000298023223876953125f) + _1336.z;
            precise float _1520 = (-0.20000000298023223876953125f) + _1456.z;
            precise float _1521 = 1.75438594818115234375f * _1516;
            precise float _1524 = 1.75438594818115234375f * _1518;
            uint _1526 = _95 >> 5u;
            uint _1530 = ByteAddressMask(_1526 + 1u, 4u);
            bool _1533 = int(_35.Load<uint>(_1530 * 4 + 0)) < int(0u);
            uint _1536 = min((_1533 ? 606783u : _35.Load<uint>(_1530 * 4 + 0)), 999999u);
            uint _1538 = min(_35.Load<uint>(_1530 * 4 + 0), 2097151u);
            uint _1546 = (332u + (_1533 ? (_35.Load<uint>(_1530 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_1538, 4u) * 4 + 0))) >> 2u;
            float2 _1553 = asfloat(uint2(raw_at(_1536).Load<uint>(_1546 * 4 + 0), raw_at(_1536).Load<uint>((_1546 + 1u) * 4 + 0)));
            float4 _1575 = tex_at(min((asuint(_1553.x) & 134217727u), 606782u)).Sample(sampler_at(64u), float2(mad(0.984375f, _469, 0.0078125f), mad(0.984375f, _471, 0.0078125f)));
            float _1577 = _1575.x;
            float _1578 = _1575.y;
            float _1579 = _1575.z;
            float4 _1585 = tex_at(min((asuint(_1553.y) & 134217727u), 606782u)).Sample(sampler_at(64u), float2(mad(0.9921875f, _469, 0.00390625f), mad(0.9921875f, _471, 0.00390625f)));
            float _1587 = _1585.x;
            float _1588 = _1585.y;
            float _1589 = _1585.z;
            precise float _1590 = _1509 * _1456.x;
            precise float _1592 = max(0.00999999977648258209228515625f, _1590) * mad(mad(mad(float(uint(mad(_1049, _1062, _1058)) == uint(mad(_1047, _1045, _1042))), mad(_1047, _900, _1055), mad(_1049, _933, _1070)), _917, mad(_1064, _1056, _1082)), _1068, mad(_917, _1072, _931));
            float _1593 = clamp(_1592, 0.0f, 1.0f);
            precise float _1597 = 1.0f / max(max(max(_1511, _1513), _1515), _1593);
            precise float _1598 = _1511 * _1597;
            precise float _1601 = _1513 * _1597;
            precise float _1604 = _1515 * _1597;
            precise float _1607 = _1593 * _1597;
            precise float _1610 = 1.75438594818115234375f * _1519;
            precise float _1612 = 1.75438594818115234375f * _1520;
            precise float _1619 = log2((_1511 == 0.0f) ? 0.0f : _1598) * mad(-19.0f, clamp(_1521, 0.0f, 1.0f), 20.0f);
            precise float _1621 = log2((_1513 == 0.0f) ? 0.0f : _1601) * mad(-19.0f, clamp(_1524, 0.0f, 1.0f), 20.0f);
            precise float _1622 = log2((_1515 == 0.0f) ? 0.0f : _1604) * mad(-19.0f, clamp(_1610, 0.0f, 1.0f), 20.0f);
            precise float _1624 = log2((_1593 == 0.0f) ? 0.0f : _1607) * mad(-19.0f, clamp(_1612, 0.0f, 1.0f), 20.0f);
            precise float _1627 = (-0.001000000047497451305389404296875f) + exp2(_1619);
            precise float _1630 = (-0.001000000047497451305389404296875f) + exp2(_1621);
            precise float _1631 = (-0.001000000047497451305389404296875f) + exp2(_1622);
            precise float _1632 = _1627 + _1630;
            precise float _1633 = (-0.001000000047497451305389404296875f) + exp2(_1624);
            precise float _1634 = _1631 + _1633;
            precise float _1635 = _1632 + _1634;
            precise float _1636 = 1.0f / _1635;
            precise float _1637 = _1627 * _1636;
            float _1640 = clamp((_1627 == 0.0f) ? 0.0f : _1637, 0.0f, 1.0f);
            precise float _1641 = _1630 * _1636;
            precise float _1644 = _1631 * _1636;
            precise float _1647 = _1633 * _1636;
            precise float _1657 = 2.400000095367431640625f * log2(0.947867333889007568359375f * (0.054999999701976776123046875f + _1577));
            float _1662 = (0.040449999272823333740234375f < _1577) ? exp2(_1657) : (0.077399380505084991455078125f * _1577);
            precise float _1667 = 2.400000095367431640625f * log2(0.947867333889007568359375f * (0.054999999701976776123046875f + _1578));
            float _1670 = (0.040449999272823333740234375f < _1578) ? exp2(_1667) : (0.077399380505084991455078125f * _1578);
            precise float _1675 = 2.400000095367431640625f * log2(0.947867333889007568359375f * (0.054999999701976776123046875f + _1579));
            float _1678 = (0.040449999272823333740234375f < _1579) ? exp2(_1675) : (0.077399380505084991455078125f * _1579);
            float _1899;
            float _1900;
            float _1901;
            float _1902;
            float _1903;
            float _1904;
            float _1905;
            float _1906;
            float _1907;
            if (!(0.0f < _1640))
            {
                _1899 = 0.0f;
                _1900 = 0.0f;
                _1901 = 0.0f;
                _1902 = 0.0f;
                _1903 = 0.0f;
                _1904 = 0.0f;
                _1905 = 0.0f;
                _1906 = 0.0f;
                _1907 = 0.0f;
            }
            else
            {
                uint _1681 = _824 << 7u;
                uint _1683 = _95 >> 5u;
                uint _1687 = ByteAddressMask(_1683 + 7u, 4u);
                bool _1690 = int(_35.Load<uint>(_1687 * 4 + 0)) < int(0u);
                uint _1693 = min(_35.Load<uint>(_1687 * 4 + 0), 2097151u);
                uint _1698 = _1690 ? (_35.Load<uint>(_1687 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_1693, 4u) * 4 + 0);
                uint _1699 = 2147483584u - _1698;
                uint _1701 = min((_1690 ? 606783u : _35.Load<uint>(_1687 * 4 + 0)), 999999u);
                float _1707 = asfloat(raw_at(_1701).Load<uint>(((min((_1681 + 52u), _1699) + _1698) >> 2u) * 4 + 0));
                uint _1711 = (min((_1681 + 112u), _1699) + _1698) >> 2u;
                float2 _1718 = asfloat(uint2(raw_at(_1701).Load<uint>(_1711 * 4 + 0), raw_at(_1701).Load<uint>((_1711 + 1u) * 4 + 0)));
                uint _1720 = asuint(_1718.x);
                uint _1724 = (min((_1681 + 20u), _1699) + _1698) >> 2u;
                float3 _1734 = asfloat(uint3(raw_at(_1701).Load<uint>(_1724 * 4 + 0), raw_at(_1701).Load<uint>((_1724 + 1u) * 4 + 0), raw_at(_1701).Load<uint>((_1724 + 2u) * 4 + 0)));
                float _1735 = _1734.x;
                float _1736 = _1734.y;
                float _1737 = _1734.z;
                float _1770;
                float _1771;
                float _1772;
                if (!_1053)
                {
                    _1770 = 0.0f;
                    _1771 = 0.0f;
                    _1772 = 0.0f;
                }
                else
                {
                    float4 _1762 = tex_at(NonUniformResourceIndex(min((_1720 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1101, _471, _1102), _1103));
                    _1770 = _1762.z * _754;
                    _1771 = _1762.y * _754;
                    _1772 = _1762.x * _754;
                }
                float _1789;
                float _1790;
                float _1791;
                if (!_1126)
                {
                    _1789 = _1770;
                    _1790 = _1771;
                    _1791 = _1772;
                }
                else
                {
                    float4 _1781 = tex_at(NonUniformResourceIndex(min((_1720 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1100, _1103));
                    _1789 = mad(_1781.z, _753, _1770);
                    _1790 = mad(_1781.y, _753, _1771);
                    _1791 = mad(_1781.x, _753, _1772);
                }
                uint _1792 = asuint(_1718.y);
                precise float _1797 = _1707 * _1670;
                bool _1798 = _1707 == 0.0f;
                precise float _1800 = _1707 * _1662;
                precise float _1804 = _1707 * _1678;
                float _1807 = _1735 * _1144;
                float _1808 = mad(0.07209999859333038330078125f, _1789, mad(0.2125000059604644775390625f, _1791, 0.7153999805450439453125f * _1790));
                float _1810 = asfloat(raw_at(_1701).Load<uint>(((min((_1681 + 48u), _1699) + _1698) >> 2u) * 4 + 0)) * ((0.0f < _1735) ? (1.0f - _1144) : _1144);
                precise float _1811 = (-0.0f) - _1790;
                precise float _1813 = (-0.0f) - _1791;
                precise float _1815 = (-0.0f) - _1789;
                float _1817 = mad(mad(_1798 ? 0.0f : _1797, _1808, _1811), _1810, _1790);
                float _1818 = mad(mad(_1798 ? 0.0f : _1800, _1808, _1813), _1810, _1791);
                float _1819 = mad(mad(_1798 ? 0.0f : _1804, _1808, _1815), _1810, _1789);
                float _1825 = mad(0.07209999859333038330078125f, _1819, mad(0.2125000059604644775390625f, _1818, 0.7153999805450439453125f * _1817));
                precise float _1826 = (-0.0f) - _1818;
                precise float _1828 = (-0.0f) - _1817;
                precise float _1830 = (-0.0f) - _1819;
                float _1850;
                float _1851;
                if (!_1053)
                {
                    _1850 = 0.0f;
                    _1851 = 0.0f;
                }
                else
                {
                    float4 _1844 = tex_at(NonUniformResourceIndex(min((_1792 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1101, _471, _1102), _1103));
                    _1850 = _1844.y * _754;
                    _1851 = _1844.x * _754;
                }
                float _1866;
                float _1867;
                if (!_1126)
                {
                    _1866 = _1850;
                    _1867 = _1851;
                }
                else
                {
                    float4 _1860 = tex_at(NonUniformResourceIndex(min((_1792 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1100, _1103));
                    _1866 = mad(_1860.y, _753, _1850);
                    _1867 = mad(_1860.x, _753, _1851);
                }
                float _1871 = mad(_1866, 2.0f, -1.0f);
                float _1873 = mad(_1867, 2.0f, -1.0f);
                bool _1876 = (1.0f < _1737) || (1.0f > _1737);
                precise float _1877 = (-0.0f) - _1871;
                precise float _1881 = (-0.0f) - _1873;
                precise float _1898 = _1640 * _1143;
                _1899 = (_1640 * _1144) * asfloat(raw_at(_1701).Load<uint>(((min((_1681 + 44u), _1699) + _1698) >> 2u) * 4 + 0));
                _1900 = mad(mad(_1736 * _1589, _1825, _1830), _1807, _1819) * _1640;
                _1901 = mad(mad(_1736 * _1588, _1825, _1828), _1807, _1817) * _1640;
                _1902 = mad(mad(_1736 * _1587, _1825, _1826), _1807, _1818) * _1640;
                _1903 = _1640 * _1145;
                _1904 = mad(_1876 ? (_1873 * _1737) : _1873, 0.5f, 0.5f) * _1640;
                _1905 = mad(_1876 ? (_1871 * _1737) : _1871, 0.5f, 0.5f) * _1640;
                _1906 = _1898;
                _1907 = mad(sqrt(max(9.9999997473787516355514526367188e-05f, mad(_1881, _1873, mad(_1877, _1871, 1.0f)))), 0.5f, 0.5f) * _1640;
            }
            float _1908 = clamp((_1630 == 0.0f) ? 0.0f : _1641, 0.0f, 1.0f);
            float _2123;
            float _2124;
            float _2125;
            float _2126;
            float _2127;
            float _2128;
            float _2129;
            float _2130;
            float _2131;
            if (!(0.0f < _1908))
            {
                _2123 = _1899;
                _2124 = _1900;
                _2125 = _1901;
                _2126 = _1902;
                _2127 = _1903;
                _2128 = _1904;
                _2129 = _1905;
                _2130 = _1906;
                _2131 = _1907;
            }
            else
            {
                uint _1911 = _837 << 7u;
                uint _1913 = _95 >> 5u;
                uint _1917 = ByteAddressMask(_1913 + 7u, 4u);
                bool _1920 = int(_35.Load<uint>(_1917 * 4 + 0)) < int(0u);
                uint _1923 = min(_35.Load<uint>(_1917 * 4 + 0), 2097151u);
                uint _1928 = _1920 ? (_35.Load<uint>(_1917 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_1923, 4u) * 4 + 0);
                uint _1929 = 2147483584u - _1928;
                uint _1931 = min((_1920 ? 606783u : _35.Load<uint>(_1917 * 4 + 0)), 999999u);
                float _1937 = asfloat(raw_at(_1931).Load<uint>(((min((_1911 + 52u), _1929) + _1928) >> 2u) * 4 + 0));
                uint _1941 = (min((_1911 + 112u), _1929) + _1928) >> 2u;
                float2 _1948 = asfloat(uint2(raw_at(_1931).Load<uint>(_1941 * 4 + 0), raw_at(_1931).Load<uint>((_1941 + 1u) * 4 + 0)));
                uint _1950 = asuint(_1948.x);
                uint _1954 = (min((_1911 + 20u), _1929) + _1928) >> 2u;
                float3 _1964 = asfloat(uint3(raw_at(_1931).Load<uint>(_1954 * 4 + 0), raw_at(_1931).Load<uint>((_1954 + 1u) * 4 + 0), raw_at(_1931).Load<uint>((_1954 + 2u) * 4 + 0)));
                float _1965 = _1964.x;
                float _1966 = _1964.y;
                float _1967 = _1964.z;
                float _2000;
                float _2001;
                float _2002;
                if (!_1053)
                {
                    _2000 = 0.0f;
                    _2001 = 0.0f;
                    _2002 = 0.0f;
                }
                else
                {
                    float4 _1992 = tex_at(NonUniformResourceIndex(min((_1950 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1224, _471, _1225), _1226));
                    _2000 = _1992.z * _754;
                    _2001 = _1992.y * _754;
                    _2002 = _1992.x * _754;
                }
                float _2019;
                float _2020;
                float _2021;
                if (!_1126)
                {
                    _2019 = _2000;
                    _2020 = _2001;
                    _2021 = _2002;
                }
                else
                {
                    float4 _2011 = tex_at(NonUniformResourceIndex(min((_1950 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1223, _1226));
                    _2019 = mad(_2011.z, _753, _2000);
                    _2020 = mad(_2011.y, _753, _2001);
                    _2021 = mad(_2011.x, _753, _2002);
                }
                uint _2022 = asuint(_1948.y);
                precise float _2026 = _1937 * _1670;
                bool _2027 = _1937 == 0.0f;
                precise float _2029 = _1937 * _1662;
                precise float _2032 = _1937 * _1678;
                float _2035 = _1965 * _1264;
                float _2036 = mad(0.07209999859333038330078125f, _2019, mad(0.2125000059604644775390625f, _2021, 0.7153999805450439453125f * _2020));
                float _2037 = asfloat(raw_at(_1931).Load<uint>(((min((_1911 + 48u), _1929) + _1928) >> 2u) * 4 + 0)) * ((0.0f < _1965) ? (1.0f - _1264) : _1264);
                precise float _2038 = (-0.0f) - _2020;
                precise float _2040 = (-0.0f) - _2021;
                precise float _2042 = (-0.0f) - _2019;
                float _2044 = mad(mad(_2027 ? 0.0f : _2026, _2036, _2038), _2037, _2020);
                float _2045 = mad(mad(_2027 ? 0.0f : _2029, _2036, _2040), _2037, _2021);
                float _2046 = mad(mad(_2027 ? 0.0f : _2032, _2036, _2042), _2037, _2019);
                float _2052 = mad(0.07209999859333038330078125f, _2046, mad(0.2125000059604644775390625f, _2045, 0.7153999805450439453125f * _2044));
                precise float _2053 = (-0.0f) - _2045;
                precise float _2055 = (-0.0f) - _2044;
                precise float _2057 = (-0.0f) - _2046;
                float _2080;
                float _2081;
                if (!_1053)
                {
                    _2080 = 0.0f;
                    _2081 = 0.0f;
                }
                else
                {
                    float4 _2074 = tex_at(NonUniformResourceIndex(min((_2022 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1224, _471, _1225), _1226));
                    _2080 = _2074.y * _754;
                    _2081 = _2074.x * _754;
                }
                float _2096;
                float _2097;
                if (!_1126)
                {
                    _2096 = _2080;
                    _2097 = _2081;
                }
                else
                {
                    float4 _2090 = tex_at(NonUniformResourceIndex(min((_2022 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1223, _1226));
                    _2096 = mad(_2090.y, _753, _2080);
                    _2097 = mad(_2090.x, _753, _2081);
                }
                float _2098 = mad(_2096, 2.0f, -1.0f);
                float _2099 = mad(_2097, 2.0f, -1.0f);
                bool _2102 = (1.0f < _1967) || (1.0f > _1967);
                precise float _2105 = (-0.0f) - _2098;
                precise float _2111 = (-0.0f) - _2099;
                _2123 = mad(_1908 * _1264, asfloat(raw_at(_1931).Load<uint>(((min((_1911 + 44u), _1929) + _1928) >> 2u) * 4 + 0)), _1899);
                _2124 = mad(mad(mad(_1966 * _1589, _2052, _2057), _2035, _2046), _1908, _1900);
                _2125 = mad(mad(mad(_1966 * _1588, _2052, _2055), _2035, _2044), _1908, _1901);
                _2126 = mad(mad(mad(_1966 * _1587, _2052, _2053), _2035, _2045), _1908, _1902);
                _2127 = mad(_1908, _1265, _1903);
                _2128 = mad(mad(_2102 ? (_2099 * _1967) : _2099, 0.5f, 0.5f), _1908, _1904);
                _2129 = mad(mad(_2102 ? (_2098 * _1967) : _2098, 0.5f, 0.5f), _1908, _1905);
                _2130 = mad(_1908, _1263, _1906);
                _2131 = mad(mad(sqrt(max(9.9999997473787516355514526367188e-05f, mad(_2111, _2099, mad(_2105, _2098, 1.0f)))), 0.5f, 0.5f), _1908, _1907);
            }
            float _2132 = clamp((_1631 == 0.0f) ? 0.0f : _1644, 0.0f, 1.0f);
            float _2347;
            float _2348;
            float _2349;
            float _2350;
            float _2351;
            float _2352;
            float _2353;
            float _2354;
            float _2355;
            if (!(0.0f < _2132))
            {
                _2347 = _2123;
                _2348 = _2124;
                _2349 = _2125;
                _2350 = _2126;
                _2351 = _2127;
                _2352 = _2128;
                _2353 = _2129;
                _2354 = _2130;
                _2355 = _2131;
            }
            else
            {
                uint _2135 = _833 << 7u;
                uint _2137 = _95 >> 5u;
                uint _2141 = ByteAddressMask(_2137 + 7u, 4u);
                bool _2144 = int(_35.Load<uint>(_2141 * 4 + 0)) < int(0u);
                uint _2147 = min(_35.Load<uint>(_2141 * 4 + 0), 2097151u);
                uint _2152 = _2144 ? (_35.Load<uint>(_2141 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_2147, 4u) * 4 + 0);
                uint _2153 = 2147483584u - _2152;
                uint _2155 = min((_2144 ? 606783u : _35.Load<uint>(_2141 * 4 + 0)), 999999u);
                float _2161 = asfloat(raw_at(_2155).Load<uint>(((min((_2135 + 52u), _2153) + _2152) >> 2u) * 4 + 0));
                uint _2165 = (min((_2135 + 112u), _2153) + _2152) >> 2u;
                float2 _2172 = asfloat(uint2(raw_at(_2155).Load<uint>(_2165 * 4 + 0), raw_at(_2155).Load<uint>((_2165 + 1u) * 4 + 0)));
                uint _2174 = asuint(_2172.x);
                uint _2178 = (min((_2135 + 20u), _2153) + _2152) >> 2u;
                float3 _2188 = asfloat(uint3(raw_at(_2155).Load<uint>(_2178 * 4 + 0), raw_at(_2155).Load<uint>((_2178 + 1u) * 4 + 0), raw_at(_2155).Load<uint>((_2178 + 2u) * 4 + 0)));
                float _2189 = _2188.x;
                float _2190 = _2188.y;
                float _2191 = _2188.z;
                float _2224;
                float _2225;
                float _2226;
                if (!_1053)
                {
                    _2224 = 0.0f;
                    _2225 = 0.0f;
                    _2226 = 0.0f;
                }
                else
                {
                    float4 _2216 = tex_at(NonUniformResourceIndex(min((_2174 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1341, _471, _1342), _1343));
                    _2224 = _2216.z * _754;
                    _2225 = _2216.y * _754;
                    _2226 = _2216.x * _754;
                }
                float _2243;
                float _2244;
                float _2245;
                if (!_1126)
                {
                    _2243 = _2224;
                    _2244 = _2225;
                    _2245 = _2226;
                }
                else
                {
                    float4 _2235 = tex_at(NonUniformResourceIndex(min((_2174 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1346, _1343));
                    _2243 = mad(_2235.z, _753, _2224);
                    _2244 = mad(_2235.y, _753, _2225);
                    _2245 = mad(_2235.x, _753, _2226);
                }
                uint _2246 = asuint(_2172.y);
                precise float _2250 = _2161 * _1670;
                bool _2251 = _2161 == 0.0f;
                precise float _2253 = _2161 * _1662;
                precise float _2256 = _2161 * _1678;
                float _2259 = _2189 * _1384;
                float _2260 = mad(0.07209999859333038330078125f, _2243, mad(0.2125000059604644775390625f, _2245, 0.7153999805450439453125f * _2244));
                float _2261 = asfloat(raw_at(_2155).Load<uint>(((min((_2135 + 48u), _2153) + _2152) >> 2u) * 4 + 0)) * ((0.0f < _2189) ? (1.0f - _1384) : _1384);
                precise float _2262 = (-0.0f) - _2244;
                precise float _2264 = (-0.0f) - _2245;
                precise float _2266 = (-0.0f) - _2243;
                float _2268 = mad(mad(_2251 ? 0.0f : _2250, _2260, _2262), _2261, _2244);
                float _2269 = mad(mad(_2251 ? 0.0f : _2253, _2260, _2264), _2261, _2245);
                float _2270 = mad(mad(_2251 ? 0.0f : _2256, _2260, _2266), _2261, _2243);
                float _2276 = mad(0.07209999859333038330078125f, _2270, mad(0.2125000059604644775390625f, _2269, 0.7153999805450439453125f * _2268));
                precise float _2277 = (-0.0f) - _2269;
                precise float _2279 = (-0.0f) - _2268;
                precise float _2281 = (-0.0f) - _2270;
                float _2304;
                float _2305;
                if (!_1053)
                {
                    _2304 = 0.0f;
                    _2305 = 0.0f;
                }
                else
                {
                    float4 _2298 = tex_at(NonUniformResourceIndex(min((_2246 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1341, _471, _1342), _1343));
                    _2304 = _2298.y * _754;
                    _2305 = _2298.x * _754;
                }
                float _2320;
                float _2321;
                if (!_1126)
                {
                    _2320 = _2304;
                    _2321 = _2305;
                }
                else
                {
                    float4 _2314 = tex_at(NonUniformResourceIndex(min((_2246 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1346, _1343));
                    _2320 = mad(_2314.y, _753, _2304);
                    _2321 = mad(_2314.x, _753, _2305);
                }
                float _2322 = mad(_2320, 2.0f, -1.0f);
                float _2323 = mad(_2321, 2.0f, -1.0f);
                bool _2326 = (1.0f < _2191) || (1.0f > _2191);
                precise float _2329 = (-0.0f) - _2322;
                precise float _2335 = (-0.0f) - _2323;
                _2347 = mad(_2132 * _1384, asfloat(raw_at(_2155).Load<uint>(((min((_2135 + 44u), _2153) + _2152) >> 2u) * 4 + 0)), _2123);
                _2348 = mad(mad(mad(_2190 * _1589, _2276, _2281), _2259, _2270), _2132, _2124);
                _2349 = mad(mad(mad(_2190 * _1588, _2276, _2279), _2259, _2268), _2132, _2125);
                _2350 = mad(mad(mad(_2190 * _1587, _2276, _2277), _2259, _2269), _2132, _2126);
                _2351 = mad(_2132, _1385, _2127);
                _2352 = mad(mad(_2326 ? (_2323 * _2191) : _2323, 0.5f, 0.5f), _2132, _2128);
                _2353 = mad(mad(_2326 ? (_2322 * _2191) : _2322, 0.5f, 0.5f), _2132, _2129);
                _2354 = mad(_2132, _1383, _2130);
                _2355 = mad(mad(sqrt(max(9.9999997473787516355514526367188e-05f, mad(_2335, _2323, mad(_2329, _2322, 1.0f)))), 0.5f, 0.5f), _2132, _2131);
            }
            float _2356 = clamp((_1633 == 0.0f) ? 0.0f : _1647, 0.0f, 1.0f);
            float _2571;
            float _2572;
            float _2573;
            float _2574;
            float _2575;
            float _2576;
            float _2577;
            float _2578;
            float _2579;
            if (!(0.0f < _2356))
            {
                _2571 = _2347;
                _2572 = _2348;
                _2573 = _2349;
                _2574 = _2350;
                _2575 = _2351;
                _2576 = _2352;
                _2577 = _2353;
                _2578 = _2354;
                _2579 = _2355;
            }
            else
            {
                uint _2359 = _1015 << 7u;
                uint _2361 = _95 >> 5u;
                uint _2365 = ByteAddressMask(_2361 + 7u, 4u);
                bool _2368 = int(_35.Load<uint>(_2365 * 4 + 0)) < int(0u);
                uint _2371 = min(_35.Load<uint>(_2365 * 4 + 0), 2097151u);
                uint _2376 = _2368 ? (_35.Load<uint>(_2365 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_2371, 4u) * 4 + 0);
                uint _2377 = 2147483584u - _2376;
                uint _2379 = min((_2368 ? 606783u : _35.Load<uint>(_2365 * 4 + 0)), 999999u);
                float _2385 = asfloat(raw_at(_2379).Load<uint>(((min((_2359 + 52u), _2377) + _2376) >> 2u) * 4 + 0));
                uint _2389 = (min((_2359 + 112u), _2377) + _2376) >> 2u;
                float2 _2396 = asfloat(uint2(raw_at(_2379).Load<uint>(_2389 * 4 + 0), raw_at(_2379).Load<uint>((_2389 + 1u) * 4 + 0)));
                uint _2398 = asuint(_2396.x);
                uint _2402 = (min((_2359 + 20u), _2377) + _2376) >> 2u;
                float3 _2412 = asfloat(uint3(raw_at(_2379).Load<uint>(_2402 * 4 + 0), raw_at(_2379).Load<uint>((_2402 + 1u) * 4 + 0), raw_at(_2379).Load<uint>((_2402 + 2u) * 4 + 0)));
                float _2413 = _2412.x;
                float _2414 = _2412.y;
                float _2415 = _2412.z;
                float _2448;
                float _2449;
                float _2450;
                if (!_1053)
                {
                    _2448 = 0.0f;
                    _2449 = 0.0f;
                    _2450 = 0.0f;
                }
                else
                {
                    float4 _2440 = tex_at(NonUniformResourceIndex(min((_2398 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1464, _471, _1465), _1466));
                    _2448 = _2440.z * _754;
                    _2449 = _2440.y * _754;
                    _2450 = _2440.x * _754;
                }
                float _2467;
                float _2468;
                float _2469;
                if (!_1126)
                {
                    _2467 = _2448;
                    _2468 = _2449;
                    _2469 = _2450;
                }
                else
                {
                    float4 _2459 = tex_at(NonUniformResourceIndex(min((_2398 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1463, _1466));
                    _2467 = mad(_2459.z, _753, _2448);
                    _2468 = mad(_2459.y, _753, _2449);
                    _2469 = mad(_2459.x, _753, _2450);
                }
                uint _2470 = asuint(_2396.y);
                precise float _2474 = _2385 * _1670;
                bool _2475 = _2385 == 0.0f;
                precise float _2477 = _2385 * _1662;
                precise float _2480 = _2385 * _1678;
                float _2483 = _2413 * _1504;
                float _2484 = mad(0.07209999859333038330078125f, _2467, mad(0.2125000059604644775390625f, _2469, 0.7153999805450439453125f * _2468));
                float _2485 = asfloat(raw_at(_2379).Load<uint>(((min((_2359 + 48u), _2377) + _2376) >> 2u) * 4 + 0)) * ((0.0f < _2413) ? (1.0f - _1504) : _1504);
                precise float _2486 = (-0.0f) - _2468;
                precise float _2488 = (-0.0f) - _2469;
                precise float _2490 = (-0.0f) - _2467;
                float _2492 = mad(mad(_2475 ? 0.0f : _2474, _2484, _2486), _2485, _2468);
                float _2493 = mad(mad(_2475 ? 0.0f : _2477, _2484, _2488), _2485, _2469);
                float _2494 = mad(mad(_2475 ? 0.0f : _2480, _2484, _2490), _2485, _2467);
                float _2500 = mad(0.07209999859333038330078125f, _2494, mad(0.2125000059604644775390625f, _2493, 0.7153999805450439453125f * _2492));
                precise float _2501 = (-0.0f) - _2493;
                precise float _2503 = (-0.0f) - _2492;
                precise float _2505 = (-0.0f) - _2494;
                float _2528;
                float _2529;
                if (!_1053)
                {
                    _2528 = 0.0f;
                    _2529 = 0.0f;
                }
                else
                {
                    float4 _2522 = tex_at(NonUniformResourceIndex(min((_2470 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(mad(_1464, _471, _1465), _1466));
                    _2528 = _2522.y * _754;
                    _2529 = _2522.x * _754;
                }
                float _2544;
                float _2545;
                if (!_1126)
                {
                    _2544 = _2528;
                    _2545 = _2529;
                }
                else
                {
                    float4 _2538 = tex_at(NonUniformResourceIndex(min((_2470 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(67u)), float2(_1463, _1466));
                    _2544 = mad(_2538.y, _753, _2528);
                    _2545 = mad(_2538.x, _753, _2529);
                }
                float _2546 = mad(_2544, 2.0f, -1.0f);
                float _2547 = mad(_2545, 2.0f, -1.0f);
                bool _2550 = (1.0f < _2415) || (1.0f > _2415);
                precise float _2553 = (-0.0f) - _2546;
                precise float _2557 = (-0.0f) - _2547;
                _2571 = mad(_2356 * _1504, asfloat(raw_at(_2379).Load<uint>(((min((_2359 + 44u), _2377) + _2376) >> 2u) * 4 + 0)), _2347);
                _2572 = mad(mad(mad(_2414 * _1589, _2500, _2505), _2483, _2494), _2356, _2348);
                _2573 = mad(mad(mad(_2414 * _1588, _2500, _2503), _2483, _2492), _2356, _2349);
                _2574 = mad(mad(mad(_2414 * _1587, _2500, _2501), _2483, _2493), _2356, _2350);
                _2575 = mad(_2356, _1505, _2351);
                _2576 = mad(mad(_2550 ? (_2547 * _2415) : _2547, 0.5f, 0.5f), _2356, _2352);
                _2577 = mad(mad(_2550 ? (_2546 * _2415) : _2546, 0.5f, 0.5f), _2356, _2353);
                _2578 = mad(_2356, _1503, _2354);
                _2579 = mad(mad(sqrt(max(9.9999997473787516355514526367188e-05f, mad(_2557, _2547, mad(_2553, _2546, 1.0f)))), 0.5f, 0.5f), _2356, _2355);
            }
            _2583 = _2571;
            _2584 = _2572;
            _2585 = _2573;
            _2586 = _2574;
            _2587 = _2575;
            _2588 = _752;
            _2589 = _2579 + _752;
            _2590 = mad(0.5f, _752, _2576);
            _2591 = mad(0.5f, _752, _2577);
            _2592 = _2578;
        }
        float _2593 = mad(-0.015625f, _467, 1.0f);
        precise float _2595 = 0.015625f * _466;
        float _2597 = frac(_2593);
        float _2599 = (_2597 >= 1.0f) ? 0.999999940395355224609375f : _2597;
        uint _2602 = _95 >> 5u;
        uint _2603 = _2602 << 2u;
        uint _2606 = ByteAddressMask(_2602 + 4u, 4u);
        bool _2609 = int(_35.Load<uint>(_2606 * 4 + 0)) < int(0u);
        uint _2612 = min(_35.Load<uint>(_2606 * 4 + 0), 2097151u);
        uint _2617 = _2609 ? (_35.Load<uint>(_2606 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_2612, 4u) * 4 + 0);
        uint _2620 = min((_2609 ? 606783u : _35.Load<uint>(_2606 * 4 + 0)), 999999u);
        uint _2627 = asuint(asfloat(raw_at(_2620).Load<uint>(((min((((uint(int(_622)) << 3u) + uint(int(_624))) << 2u), (2147483584u - _2617)) + _2617) >> 2u) * 4 + 0)));
        uint _2630 = ByteAddressMask(_2602 + 10u, 4u);
        bool _2633 = int(_35.Load<uint>(_2630 * 4 + 0)) < int(0u);
        uint _2637 = min((_2633 ? 606783u : _35.Load<uint>(_2630 * 4 + 0)), 999999u);
        uint _2647 = _2627 & 255u;
        bool _2650 = _2647 == 255u;
        float _2651 = float(int(_2647 << 8u));
        precise float _2652 = _2651 * _2593;
        uint _2653 = asuint(_2652);
        precise float _2654 = _2651 * _2595;
        uint _2655 = asuint(_2654);
        float _2663 = asfloat(QuadReadLaneAt(_2653, 0u));
        precise float _2664 = asfloat(QuadReadLaneAt(_2653, 1u)) - _2663;
        precise float _2666 = asfloat(QuadReadLaneAt(_2653, 2u)) - _2663;
        float _2668 = asfloat(QuadReadLaneAt(_2655, 0u));
        precise float _2669 = asfloat(QuadReadLaneAt(_2655, 2u)) - _2668;
        precise float _2671 = asfloat(QuadReadLaneAt(_2655, 1u)) - _2668;
        precise float _2672 = _2664 * _2664;
        precise float _2673 = _2666 * _2666;
        float _2674 = mad(_2671, _2671, _2672);
        float _2675 = mad(_2669, _2669, _2673);
        float _2679 = log2(max(_2674, _2675));
        precise float _2680 = _2679 - log2(min(_2674, _2675));
        precise float _2681 = _2680 * 0.5f;
        precise float _2683 = asfloat(uint2(_548, raw_at(_2637).Load<uint>(((((_2633 ? (_35.Load<uint>(_2630 * 4 + 0) << 4u) : 0u) + 16u) >> 2u) + 1u) * 4 + 0))).y - min(2.0f, _2681);
        float _2686 = max(0.0f, mad(0.5f, _2679, _2683));
        precise float _2688 = (-8.0f) + log2(_2651);
        uint _2692 = 8u & 31u;
        uint _2695 = spvBitfieldUExtract(_2627, _2692, min((12u & 31u), (32u - _2692)));
        float _2696 = float(int(uint(int(_2686))));
        precise float _2697 = (-0.0f) - floor(_2595);
        float _2698 = mad(0.015625f, _466, _2697);
        uint _2757;
        uint _2758;
        uint _2759;
        if ((_2696 >= _2688) || _2650)
        {
            _2757 = 15u;
            _2758 = 15u;
            _2759 = 15u;
        }
        else
        {
            uint _2702 = uint(_2696);
            uint _2703 = 31u & _2702;
            float _2710 = float(int((_2627 & 255u) >> _2703));
            uint _2711 = _95 >> 5u;
            uint _2715 = ByteAddressMask(_2711 + 10u, 4u);
            bool _2718 = int(_35.Load<uint>(_2715 * 4 + 0)) < int(0u);
            uint _2722 = min((_2718 ? 606783u : _35.Load<uint>(_2715 * 4 + 0)), 999999u);
            uint _2743 = asuint(tex_at(min((asuint(asfloat(uint4(_548, _548, _548, raw_at(_2722).Load<uint>((((_2718 ? (_35.Load<uint>(_2715 * 4 + 0) << 4u) : 0u) >> 2u) + 3u) * 4 + 0))).w) & 134217727u), 606782u)).Load(int3(uint2(uint(int(mad(_2710, _2698, float(int((_2627 >> 20u) >> _2703))))), uint(int(mad(_2710, _2599, float(int(_2695 >> _2703)))))), _2702)).x);
            uint _2746 = 10u & 31u;
            uint _2751 = 4u & 31u;
            _2757 = spvBitfieldUExtract(_2743, _2751, min((6u & 31u), (32u - _2751)));
            _2758 = 15u & _2743;
            _2759 = spvBitfieldUExtract(_2743, _2746, min((6u & 31u), (32u - _2746)));
        }
        precise float _2760 = 1.0f + _2696;
        uint _2817;
        uint _2818;
        uint _2819;
        if ((_2760 >= _2688) || _2650)
        {
            _2817 = 15u;
            _2818 = 15u;
            _2819 = 15u;
        }
        else
        {
            uint _2764 = uint(_2760);
            uint _2765 = 31u & _2764;
            float _2772 = float(int((_2627 & 255u) >> _2765));
            uint _2773 = _95 >> 5u;
            uint _2777 = ByteAddressMask(_2773 + 10u, 4u);
            bool _2780 = int(_35.Load<uint>(_2777 * 4 + 0)) < int(0u);
            uint _2784 = min((_2780 ? 606783u : _35.Load<uint>(_2777 * 4 + 0)), 999999u);
            uint4 _2803 = utex_at(min((asuint(asfloat(uint4(_548, _548, _548, raw_at(_2784).Load<uint>((((_2780 ? (_35.Load<uint>(_2777 * 4 + 0) << 4u) : 0u) >> 2u) + 3u) * 4 + 0))).w) & 134217727u), 606782u)).Load(int3(uint2(uint(int(mad(_2772, _2698, float(int((_2627 >> 20u) >> _2765))))), uint(int(mad(_2772, _2599, float(int(_2695 >> _2765)))))), _2764));
            uint _2805 = _2803.x;
            uint _2807 = 10u & 31u;
            uint _2812 = 4u & 31u;
            _2817 = spvBitfieldUExtract(_2805, _2812, min((6u & 31u), (32u - _2812)));
            _2818 = spvBitfieldUExtract(_2805, _2807, min((6u & 31u), (32u - _2807)));
            _2819 = 15u & _2805;
        }
        precise float _2820 = _2686 - _2696;
        float _2821 = clamp(_2820, 0.0f, 1.0f);
        bool _2823 = 15u == _2758;
        bool _2825 = 15u == _2819;
        float _2827 = float(15u != _2758);
        float _2829 = mad(float(15u != _2819) - _2827, _2821, _2827);
        float _3023;
        uint _3024;
        float _3025;
        float _3026;
        float _3027;
        float _3028;
        float _3029;
        float _3030;
        float _3031;
        float _3032;
        if (!(_2825 || _2823))
        {
            _3023 = 0.0f;
            _3024 = 1u;
            _3025 = 0.0f;
            _3026 = 0.0f;
            _3027 = 0.0f;
            _3028 = 0.0f;
            _3029 = 0.0f;
            _3030 = 0.0f;
            _3031 = 0.0f;
            _3032 = 0.0f;
        }
        else
        {
            precise float _2832 = 8.0f * _469;
            precise float _2833 = 1.0f - _471;
            precise float _2835 = 8.0f * _2833;
            uint _2839 = _95 >> 5u;
            uint _2843 = ByteAddressMask(_2839 + 1u, 4u);
            bool _2846 = int(_35.Load<uint>(_2843 * 4 + 0)) < int(0u);
            uint _2849 = min((_2846 ? 606783u : _35.Load<uint>(_2843 * 4 + 0)), 999999u);
            uint _2851 = min(_35.Load<uint>(_2843 * 4 + 0), 2097151u);
            uint _2856 = _2846 ? (_35.Load<uint>(_2843 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_2851, 4u) * 4 + 0);
            uint _2863 = asuint(asfloat(raw_at(_2849).Load<uint>(((360u + _2856) >> 2u) * 4 + 0)));
            uint _2869 = min(_2863, ((4294967292u & (uint(_2835) << 1u)) + (uint(_2832) >> 1u))) << 2u;
            uint _2871 = 2147483584u - _2856;
            float _2910;
            float _2911;
            if (_2863 == 0u)
            {
                _2910 = _469;
                _2911 = _471;
            }
            else
            {
                precise float _2901 = 4.0f * _469;
                precise float _2903 = 4.0f * _471;
                precise float _2906 = (-0.0f) - floor(_2901);
                precise float _2908 = (-0.0f) - floor(_2903);
                _2910 = mad(_469, 4.0f, _2906);
                _2911 = mad(_471, 4.0f, _2908);
            }
            uint _2915 = asuint(asfloat(raw_at(_2849).Load<uint>(((min((256u + _2869), _2871) + _2856) >> 2u) * 4 + 0)));
            float4 _2924 = tex_at(NonUniformResourceIndex(min((asuint(asfloat(raw_at(_2849).Load<uint>(((min((64u + _2869), _2871) + _2856) >> 2u) * 4 + 0))) & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(78u)), float2(_2910, _2911));
            float4 _2934 = tex_at(NonUniformResourceIndex(min((asuint(asfloat(raw_at(_2849).Load<uint>(((min((128u + _2869), _2871) + _2856) >> 2u) * 4 + 0))) & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(78u)), float2(_2910, _2911));
            float4 _2944 = tex_at(NonUniformResourceIndex(min((asuint(asfloat(raw_at(_2849).Load<uint>(((min((192u + _2869), _2871) + _2856) >> 2u) * 4 + 0))) & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(78u)), float2(_2910, _2911));
            float _2961;
            float _2962;
            if (!(0u != _2915))
            {
                _2961 = _2934.z;
                _2962 = _2944.z;
            }
            else
            {
                _2961 = tex_at(NonUniformResourceIndex(min((_2915 & 134217727u), 606782u))).Sample(sampler_at(NonUniformResourceIndex(78u)), float2(_2910, _2911)).y;
                _2962 = _2944.x;
            }
            float _2967 = rsqrt(max(mad(TEXCOORD_4.z, TEXCOORD_4.z, mad(TEXCOORD_4.x, TEXCOORD_4.x, TEXCOORD_4.y * TEXCOORD_4.y)), 1.1754943508222875079687365372222e-38f));
            float _2968 = rsqrt(max(mad(TEXCOORD_5.z, TEXCOORD_5.z, mad(TEXCOORD_5.x, TEXCOORD_5.x, TEXCOORD_5.y * TEXCOORD_5.y)), 1.1754943508222875079687365372222e-38f));
            float _2969 = _2967 * TEXCOORD_4.x;
            float _2970 = _2967 * TEXCOORD_4.y;
            float _2971 = _2967 * TEXCOORD_4.z;
            float _2972 = _2968 * TEXCOORD_5.x;
            float _2973 = _2968 * TEXCOORD_5.y;
            float _2974 = _2968 * TEXCOORD_5.z;
            float _2978 = mad(_2934.y, 2.0f, -1.0f);
            float _2979 = mad(_2934.x, 2.0f, -1.0f);
            precise float _2983 = (-0.0f) - _2978;
            precise float _2988 = (-0.0f) - _2979;
            float _2991 = rsqrt(max(mad(_2971, _2971, mad(_2969, _2969, _2970 * _2970)), 1.1754943508222875079687365372222e-38f));
            float _2994 = rsqrt(max(mad(_2974, _2974, mad(_2972, _2972, _2973 * _2973)), 1.1754943508222875079687365372222e-38f));
            float _2996 = rsqrt(max(mad(_680, _680, mad(_681, _681, _682 * _682)), 1.1754943508222875079687365372222e-38f));
            float _3002 = sqrt(max(9.9999997473787516355514526367188e-05f, mad(_2988, _2979, mad(_2983, _2978, 1.0f))));
            _3023 = 1.0f - _2944.y;
            _3024 = uint(_2825 ? (!_2823) : _2823);
            _3025 = mad(mad(_3002, _2996 * _680, mad(_2979, _2996 * _681, _2978 * (_2996 * _682))), 0.5f, 0.5f);
            _3026 = mad(mad(_3002, _2994 * _2974, mad(_2979, _2994 * _2972, _2978 * (_2994 * _2973))), 0.5f, 0.5f);
            _3027 = mad(mad(_3002, _2991 * _2971, mad(_2979, _2991 * _2969, _2978 * (_2991 * _2970))), 0.5f, 0.5f);
            _3028 = _2924.x;
            _3029 = _2924.y;
            _3030 = _2924.z;
            _3031 = _2961;
            _3032 = _2962;
        }
        float _3325;
        float _3326;
        float _3327;
        float _3328;
        float _3329;
        float _3330;
        float _3331;
        float _3332;
        float _3333;
        if (!(0u != _3024))
        {
            _3325 = _3023;
            _3326 = _3025;
            _3327 = _3026;
            _3328 = _3027;
            _3329 = _3028;
            _3330 = _3029;
            _3331 = _3030;
            _3332 = _3031;
            _3333 = _3032;
        }
        else
        {
            float _3165;
            float _3166;
            float _3167;
            float _3168;
            float _3169;
            float _3170;
            float _3171;
            float _3172;
            float _3173;
            if (_2823)
            {
                _3165 = _3028;
                _3166 = _3029;
                _3167 = _3030;
                _3168 = _3025;
                _3169 = _3027;
                _3170 = _3026;
                _3171 = _3031;
                _3172 = _3023;
                _3173 = _3032;
            }
            else
            {
                float _3039 = float((_2627 & 255u) >> _2758);
                precise float _3040 = 0.01515151560306549072265625f + float(_2759);
                precise float _3042 = 0.01515151560306549072265625f + float(_2757);
                precise float _3043 = _3039 * _2698;
                precise float _3044 = _3039 * _2599;
                uint _3047 = _95 >> 5u;
                uint _3051 = ByteAddressMask(_3047 + 10u, 4u);
                bool _3054 = int(_35.Load<uint>(_3051 * 4 + 0)) < int(0u);
                uint _3058 = min((_3054 ? 606783u : _35.Load<uint>(_3051 * 4 + 0)), 999999u);
                uint _3060 = (_3054 ? (_35.Load<uint>(_3051 * 4 + 0) << 4u) : 0u) >> 2u;
                float3 _3070 = asfloat(uint3(raw_at(_3058).Load<uint>(_3060 * 4 + 0), raw_at(_3058).Load<uint>((_3060 + 1u) * 4 + 0), raw_at(_3058).Load<uint>((_3060 + 2u) * 4 + 0)));
                precise float _3079 = (-0.0f) - float(int(uint(int(_3043))));
                precise float _3081 = (-0.0f) - float(int(uint(int(_3044))));
                uint _3087 = min((asuint(_3070.x) & 134217727u), 606782u);
                uint _3090_dummy_parameter;
                uint _3091;
                spvTextureSize(tex_at(_3087), 0u, _3091);
                uint4 _3092 = uint4(spvTextureSize(tex_at(_3087), 0u, _3090_dummy_parameter), _548, _3091);
                uint _3096 = _3092.x - 1u;
                uint _3101 = 2u & 31u;
                uint _3106 = spvBitfieldUExtract(_3096, _3101, min((14u & 31u), (32u - _3101))) | ((_3092.y - 1u) << 14u);
                uint _3113 = 14u & 31u;
                uint _3119 = 12u & 31u;
                uint _3122 = spvBitfieldUExtract(2415923116u | ((_3092.w - 1u) << 16u), _3119, min((4u & 31u), (32u - _3119)));
                precise float _3131 = 1.0f / float((spvBitfieldUExtract(_3106, _3113, min((16u & 31u), (32u - _3113))) + 1u) >> _3122);
                precise float _3132 = 1.0f / float(((((_3096 & 3u) | (_3106 << 2u)) & 65535u) + 1u) >> _3122);
                precise float _3133 = 264.0f * _3131;
                precise float _3135 = 264.0f * _3132;
                precise float _3136 = _3133 * mad(0.96969699859619140625f, mad(_3039, _2599, _3081), _3042);
                precise float _3137 = _3135 * mad(0.96969699859619140625f, mad(_3039, _2698, _3079), _3040);
                float4 _3141 = tex_at(_3087).SampleLevel(sampler_at(78u), float2(_3137, _3136), _2696);
                float4 _3151 = tex_at(min((asuint(_3070.y) & 134217727u), 606782u)).SampleLevel(sampler_at(78u), float2(_3137, _3136), _2696);
                float4 _3161 = tex_at(min((asuint(_3070.z) & 134217727u), 606782u)).SampleLevel(sampler_at(78u), float2(_3137, _3136), _2696);
                _3165 = _3141.x;
                _3166 = _3141.y;
                _3167 = _3141.z;
                _3168 = 1.0f;
                _3169 = _3151.x;
                _3170 = _3151.y;
                _3171 = _3151.z;
                _3172 = _3161.y;
                _3173 = _3161.z;
            }
            float _3298;
            float _3299;
            float _3300;
            float _3301;
            float _3302;
            float _3303;
            float _3304;
            float _3305;
            float _3306;
            if (_2825)
            {
                _3298 = _3023;
                _3299 = _3025;
                _3300 = _3026;
                _3301 = _3027;
                _3302 = _3028;
                _3303 = _3029;
                _3304 = _3030;
                _3305 = _3031;
                _3306 = _3032;
            }
            else
            {
                float _3178 = float((_2627 & 255u) >> _2819);
                precise float _3179 = 0.01515151560306549072265625f + float(_2818);
                precise float _3180 = 0.01515151560306549072265625f + float(_2817);
                precise float _3181 = _3178 * _2698;
                precise float _3182 = _3178 * _2599;
                uint _3185 = _95 >> 5u;
                uint _3189 = ByteAddressMask(_3185 + 10u, 4u);
                bool _3192 = int(_35.Load<uint>(_3189 * 4 + 0)) < int(0u);
                uint _3196 = min((_3192 ? 606783u : _35.Load<uint>(_3189 * 4 + 0)), 999999u);
                uint _3198 = (_3192 ? (_35.Load<uint>(_3189 * 4 + 0) << 4u) : 0u) >> 2u;
                float3 _3208 = asfloat(uint3(raw_at(_3196).Load<uint>(_3198 * 4 + 0), raw_at(_3196).Load<uint>((_3198 + 1u) * 4 + 0), raw_at(_3196).Load<uint>((_3198 + 2u) * 4 + 0)));
                precise float _3217 = (-0.0f) - float(int(uint(int(_3181))));
                precise float _3219 = (-0.0f) - float(int(uint(int(_3182))));
                uint _3224 = min((asuint(_3208.x) & 134217727u), 606782u);
                uint _3227_dummy_parameter;
                uint _3228;
                spvTextureSize(tex_at(_3224), 0u, _3228);
                uint4 _3229 = uint4(spvTextureSize(tex_at(_3224), 0u, _3227_dummy_parameter), _548, _3228);
                uint _3233 = _3229.x - 1u;
                uint _3237 = 2u & 31u;
                uint _3242 = spvBitfieldUExtract(_3233, _3237, min((14u & 31u), (32u - _3237))) | ((_3229.y - 1u) << 14u);
                uint _3248 = 14u & 31u;
                uint _3254 = 12u & 31u;
                uint _3257 = spvBitfieldUExtract(2415923116u | ((_3229.w - 1u) << 16u), _3254, min((4u & 31u), (32u - _3254)));
                precise float _3265 = 1.0f / float((spvBitfieldUExtract(_3242, _3248, min((16u & 31u), (32u - _3248))) + 1u) >> _3257);
                precise float _3266 = 1.0f / float(((((_3233 & 3u) | (_3242 << 2u)) & 65535u) + 1u) >> _3257);
                precise float _3267 = 264.0f * _3265;
                precise float _3268 = 264.0f * _3266;
                precise float _3269 = _3267 * mad(0.96969699859619140625f, mad(_3178, _2599, _3219), _3180);
                precise float _3270 = _3268 * mad(0.96969699859619140625f, mad(_3178, _2698, _3217), _3179);
                float4 _3278 = tex_at(min((asuint(_3208.z) & 134217727u), 606782u)).SampleLevel(sampler_at(78u), float2(_3270, _3269), _2760);
                float4 _3287 = tex_at(min((asuint(_3208.y) & 134217727u), 606782u)).SampleLevel(sampler_at(78u), float2(_3270, _3269), _2760);
                float4 _3293 = tex_at(_3224).SampleLevel(sampler_at(78u), float2(_3270, _3269), _2760);
                _3298 = _3278.y;
                _3299 = 1.0f;
                _3300 = _3287.y;
                _3301 = _3287.x;
                _3302 = _3293.x;
                _3303 = _3293.y;
                _3304 = _3293.z;
                _3305 = _3287.z;
                _3306 = _3278.z;
            }
            precise float _3317 = _3306 - _3173;
            _3325 = mad(_3298 - _3172, _2821, _3172);
            _3326 = mad(_3299 - _3168, _2821, _3168);
            _3327 = mad(_3300 - _3170, _2821, _3170);
            _3328 = mad(_3301 - _3169, _2821, _3169);
            _3329 = mad(_3302 - _3165, _2821, _3165);
            _3330 = mad(_3303 - _3166, _2821, _3166);
            _3331 = mad(_3304 - _3167, _2821, _3167);
            _3332 = mad(_3305 - _3171, _2821, _3171);
            _3333 = mad(_3317, _2821, _3173);
        }
        precise float _3334 = (-0.000244140625f) + _471;
        precise float _3335 = (-0.000244140625f) + _469;
        precise float _3336 = 0.000244140625f + _469;
        precise float _3337 = 0.000244140625f + _471;
        precise float _3338 = (-0.4941176474094390869140625f) + _2592;
        float _3344 = mad(_3325, _2588, _2587);
        float _3345 = mad(_3328 - _2590, _2588, _2590);
        float _3346 = mad(_3327 - _2591, _2588, _2591);
        float _3347 = mad(_3331, _2588, _2584);
        uint _3349 = min((_667 & 134217727u), 606782u);
        float4 _3354 = tex_at(_3349).SampleLevel(_47, float2(_3335, _3334), 1.0f);
        float4 _3360 = tex_at(_3349).SampleLevel(_47, float2(_3335, _3337), 1.0f);
        float4 _3366 = tex_at(_3349).SampleLevel(_47, float2(_3336, _3337), 1.0f);
        float4 _3372 = tex_at(_3349).SampleLevel(_47, float2(_3336, _3334), 1.0f);
        float _3378 = mad(_3330, _2588, _2585);
        float _3379 = mad(_3329, _2588, _2586);
        uint _3381 = min((_665 & 134217727u), 606782u);
        float4 _3385 = tex_at(_3381).SampleLevel(_47, float2(_3336, _3337), 0.0f);
        float _3387 = _3385.x;
        float _3388 = _3385.y;
        float _3389 = _3385.z;
        float4 _3390 = tex_at(_3381).SampleLevel(_47, float2(_3335, _3337), 0.0f);
        float _3392 = _3390.x;
        float _3393 = _3390.y;
        float _3394 = _3390.z;
        float4 _3395 = tex_at(_3381).SampleLevel(_47, float2(_3335, _3334), 0.0f);
        float _3397 = _3395.x;
        float _3398 = _3395.y;
        float _3399 = _3395.z;
        precise float _3400 = 255.0f * _3354.y;
        precise float _3401 = 255.0f * _3354.x;
        precise float _3402 = 255.0f * _3354.z;
        precise float _3403 = 255.0f * _3372.y;
        precise float _3404 = 255.0f * _3366.y;
        uint _3405 = uint(_3400);
        uint _3406 = uint(_3401);
        precise float _3407 = 255.0f * _3360.y;
        uint _3408 = uint(_3403);
        precise float _3409 = 255.0f * _3372.x;
        precise float _3410 = 255.0f * _3366.x;
        precise float _3411 = 255.0f * _3360.x;
        precise float _3412 = 255.0f * _3354.w;
        float4 _3415 = tex_at(_3381).SampleLevel(_47, float2(_3336, _3334), 0.0f);
        float _3417 = _3415.x;
        float _3418 = _3415.y;
        float _3419 = _3415.z;
        uint _3420 = uint(_3407);
        uint _3421 = uint(_3404);
        precise float _3422 = 255.0f * _3360.w;
        uint _3423 = uint(_3412);
        precise float _3424 = 255.0f * _3372.w;
        uint _3425 = uint(_3411);
        uint _3427 = uint(_3410);
        uint _3428 = uint(_3409);
        float _3429 = float(_3405);
        precise float _3430 = 255.0f * _3366.w;
        float _3431 = float(_3420);
        precise float _3433 = 255.0f * _3366.z;
        precise float _3434 = 255.0f * _3360.z;
        precise float _3435 = 255.0f * _3372.z;
        uint _3438 = uint(_3422);
        uint _3439 = uint(_3430);
        precise float _3440 = float(_3408) - _3429;
        uint _3441 = uint(_3424);
        precise float _3442 = float(_3421) - _3431;
        float _3443 = float(_3406);
        float _3445 = float(_3425);
        float _3447 = float(_3405 == _3408);
        precise float _3449 = 1.0f - _3398;
        uint _3452 = uint(_3434);
        uint _3453 = uint(_3433);
        precise float _3455 = float(_3428) - _3443;
        precise float _3456 = float(_3427) - _3445;
        float _3457 = float(_3420 == _3421);
        uint _3459 = uint(_3402);
        uint _3460 = uint(_3435);
        float _3461 = float(_3423);
        float _3463 = float(_3438);
        precise float _3468 = float(_3441) - _3461;
        precise float _3469 = float(_3439) - _3463;
        precise float _3470 = _3393 - _3398;
        float _3471 = float(_3406 == _3428);
        precise float _3474 = _3449 - _3397;
        precise float _3475 = 1.0f - _3388;
        float _3478 = float(_3459);
        float _3480 = float(_3452);
        float _3481 = float(_3425 == _3427);
        float _3484 = float(_3423 == _3441);
        precise float _3486 = _3474 - _3399;
        float _3487 = clamp(_3486, 0.0f, 1.0f);
        precise float _3488 = _3388 - _3393;
        precise float _3490 = _3475 - _3387;
        precise float _3491 = float(_3453) - _3480;
        float _3493 = frac(mad(2048.0f, _469, -0.5f));
        float _3495 = (_3493 >= 1.0f) ? 0.999999940395355224609375f : _3493;
        precise float _3496 = _3392 - _3397;
        precise float _3497 = float(_3460) - _3478;
        float _3498 = float(_3438 == _3439);
        float _3502 = float(_3405 == _3420);
        precise float _3503 = _3502 * _3470;
        float _3504 = float(_3459 == _3460);
        precise float _3506 = _3387 - _3392;
        float _3507 = float(_3452 == _3453);
        float _3510 = float(_3406 == _3425);
        precise float _3511 = _3510 * _3496;
        precise float _3514 = 1.0f - _3393;
        precise float _3520 = _3514 - _3392;
        precise float _3521 = _3490 - _3389;
        precise float _3524 = _3520 - _3394;
        float _3525 = clamp(_3524, 0.0f, 1.0f);
        precise float _3526 = clamp(_3521, 0.0f, 1.0f) - _3525;
        precise float _3527 = 1.0f - _3418;
        precise float _3528 = _3418 - _3398;
        precise float _3529 = _3527 - _3417;
        precise float _3530 = _3417 - _3397;
        precise float _3532 = _3447 * _3528;
        precise float _3533 = (-0.0f) - _3503;
        precise float _3535 = _3529 - _3419;
        precise float _3538 = _3393 - mad(_3447, _3528, _3398);
        precise float _3539 = _3495 * _3532;
        precise float _3540 = _3471 * _3530;
        precise float _3541 = (-0.0f) - _3511;
        precise float _3543 = _3392 - mad(_3471, _3530, _3397);
        precise float _3545 = (-0.0f) - _3539;
        precise float _3547 = _3495 * _3540;
        precise float _3548 = _3394 - _3399;
        precise float _3552 = (-0.0f) - _3547;
        float _3554 = frac(mad(2048.0f, _471, -0.5f));
        float _3556 = (_3554 >= 1.0f) ? 0.999999940395355224609375f : _3554;
        uint _3561 = _3405 << 7u;
        uint _3564 = _95 >> 5u;
        uint _3568 = ByteAddressMask(_3564 + 7u, 4u);
        bool _3571 = int(_35.Load<uint>(_3568 * 4 + 0)) < int(0u);
        uint _3574 = min(_35.Load<uint>(_3568 * 4 + 0), 2097151u);
        uint _3579 = _3571 ? (_35.Load<uint>(_3568 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_3574, 4u) * 4 + 0);
        uint _3580 = 2147483584u - _3579;
        uint _3582 = min((_3571 ? 606783u : _35.Load<uint>(_3568 * 4 + 0)), 999999u);
        precise float _3589 = clamp(_3535, 0.0f, 1.0f) - _3487;
        precise float _3590 = _3419 - _3399;
        precise float _3591 = _3389 - _3394;
        float _3592 = float(_3459 == _3452);
        precise float _3593 = _3592 * _3548;
        float _3595 = mad(mad(mad(float(uint(mad(_3447, _3440, _3429)) == uint(mad(_3457, _3442, _3431))), mad(_3457, _3488, _3538), mad(_3447, _3528, _3533)), _3495, mad(_3502, _3470, _3545)), _3556, mad(_3495, _3532, _3398));
        uint _3596 = _3406 << 7u;
        precise float _3612 = _3525 - _3487;
        precise float _3614 = _3504 * _3590;
        precise float _3615 = (-0.0f) - _3593;
        uint _3617 = _3423 << 7u;
        uint _3625 = _3459 << 7u;
        precise float _3640 = _3525 - mad(_3484, _3589, _3487);
        float _3641 = float(_3423 == _3438);
        precise float _3642 = _3641 * _3612;
        precise float _3643 = _3484 * _3589;
        precise float _3644 = _3394 - mad(_3504, _3590, _3399);
        precise float _3653 = (-0.0f) - _3642;
        precise float _3655 = _3495 * _3643;
        precise float _3658 = _3495 * _3614;
        precise float _3661 = (-0.0f) - _3655;
        precise float _3664 = (-0.0f) - _3658;
        float _3666 = mad(mad(mad(float(uint(mad(_3471, _3455, _3443)) == uint(mad(_3481, _3456, _3445))), mad(_3481, _3506, _3543), mad(_3471, _3530, _3541)), _3495, mad(_3510, _3496, _3552)), _3556, mad(_3495, _3540, _3397));
        float _3681 = mad(mad(mad(float(uint(mad(_3484, _3468, _3461)) == uint(mad(_3498, _3469, _3463))), mad(_3498, _3526, _3640), mad(_3484, _3589, _3653)), _3495, mad(_3641, _3612, _3661)), _3556, mad(_3495, _3643, _3487));
        float _3682 = mad(mad(mad(float(uint(mad(_3504, _3497, _3478)) == uint(mad(_3507, _3491, _3480))), mad(_3507, _3591, _3644), mad(_3504, _3590, _3615)), _3495, mad(_3592, _3548, _3664)), _3556, mad(_3495, _3614, _3399));
        precise float _3683 = asfloat(raw_at(_3582).Load<uint>(((min((_3561 + 80u), _3580) + _3579) >> 2u) * 4 + 0)) * _3595;
        float _3691 = clamp(mad(-0.20000000298023223876953125f, (-10.0f) + _600, 1.0f), 0.0f, 1.0f);
        float _3692 = mad(_3326 - _2589, _2588, _2589);
        float _4562;
        float _4563;
        float _4564;
        float _4565;
        float _4566;
        float _4567;
        float _4568;
        if (!(0.0f < _3691))
        {
            _4562 = _3347;
            _4563 = _3378;
            _4564 = _3379;
            _4565 = _3344;
            _4566 = _3692;
            _4567 = _3345;
            _4568 = _3346;
        }
        else
        {
            uint _3697 = _95 >> 5u;
            uint _3698 = _3697 << 2u;
            uint _3701 = ByteAddressMask(_3697 + 7u, 4u);
            bool _3704 = int(_35.Load<uint>(_3701 * 4 + 0)) < int(0u);
            uint _3707 = min(_35.Load<uint>(_3701 * 4 + 0), 2097151u);
            uint _3712 = _3704 ? (_35.Load<uint>(_3701 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_3707, 4u) * 4 + 0);
            uint _3715 = min((_3704 ? 606783u : _35.Load<uint>(_3701 * 4 + 0)), 999999u);
            uint _3718 = (min(((_3406 << 7u) + 64u), (2147483584u - _3712)) + _3712) >> 2u;
            float4 _3731 = asfloat(uint4(raw_at(_3715).Load<uint>(_3718 * 4 + 0), raw_at(_3715).Load<uint>((_3718 + 1u) * 4 + 0), raw_at(_3715).Load<uint>((_3718 + 2u) * 4 + 0), raw_at(_3715).Load<uint>((_3718 + 3u) * 4 + 0)));
            float _3733 = _3731.y;
            uint _3738 = ByteAddressMask(_3697 + 1u, 4u);
            bool _3741 = int(_35.Load<uint>(_3738 * 4 + 0)) < int(0u);
            uint _3744 = min((_3741 ? 606783u : _35.Load<uint>(_3738 * 4 + 0)), 999999u);
            uint _3746 = min(_35.Load<uint>(_3738 * 4 + 0), 2097151u);
            uint _3758 = asuint(asfloat(raw_at(_3744).Load<uint>(((356u + (_3741 ? (_35.Load<uint>(_3738 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_3746, 4u) * 4 + 0))) >> 2u) * 4 + 0)));
            float _3760 = clamp(_3691 * _3731.x, 0.0f, 1.0f);
            float _3762 = clamp(_3691 * _3733, 0.0f, 1.0f);
            float _3763 = _3762 + _3760;
            float _3926;
            float _3927;
            float _3928;
            float _3929;
            float _3930;
            float _3931;
            float _3932;
            if (!((0.0f < _3763) || (0.0f > _3763)))
            {
                _3926 = _3347;
                _3927 = _3378;
                _3928 = _3379;
                _3929 = _3344;
                _3930 = _3692;
                _3931 = _3345;
                _3932 = _3346;
            }
            else
            {
                float _3770 = mad(_3346, 2.0f, -1.0f);
                float _3771 = mad(_3345, 2.0f, -1.0f);
                precise float _3774 = (-0.0f) - _3770;
                float _3777 = clamp(max(1.0f, _3733) * _3691, 0.0f, 1.0f) * _3666;
                precise float _3778 = (-0.0f) - _3771;
                uint _3781 = _95 >> 5u;
                uint _3785 = ByteAddressMask(_3781 + 6u, 4u);
                uint2 _3791 = uint2(_35.Load<uint>(_3785 * 4 + 0), _35.Load<uint>((_3785 + 1u) * 4 + 0));
                uint _3792 = _3791.x;
                bool _3793 = int(_3792) < int(0u);
                uint _3796 = min((_3793 ? 606783u : _3792), 999999u);
                uint _3798 = min(_3792, 2097151u);
                uint _3804 = (_3793 ? (_3792 << 4u) : _39.Load<uint>(ByteAddressMask(_3798, 4u) * 4 + 0)) >> 2u;
                float3 _3814 = asfloat(uint3(raw_at(_3796).Load<uint>(_3804 * 4 + 0), raw_at(_3796).Load<uint>((_3804 + 1u) * 4 + 0), raw_at(_3796).Load<uint>((_3804 + 2u) * 4 + 0)));
                float _3815 = _3814.x;
                float _3816 = _3814.y;
                float _3817 = _3814.z;
                uint _3818 = _3406 << 7u;
                uint _3819 = _3791.y;
                bool _3820 = int(_3819) < int(0u);
                uint _3823 = min(_3819, 2097151u);
                uint _3828 = _3820 ? (_3819 << 4u) : _39.Load<uint>(ByteAddressMask(_3823, 4u) * 4 + 0);
                uint _3829 = 2147483584u - _3828;
                uint _3831 = min((_3820 ? 606783u : _3819), 999999u);
                uint _3834 = (min(_3818, _3829) + _3828) >> 2u;
                float4 _3847 = asfloat(uint4(raw_at(_3831).Load<uint>(_3834 * 4 + 0), raw_at(_3831).Load<uint>((_3834 + 1u) * 4 + 0), raw_at(_3831).Load<uint>((_3834 + 2u) * 4 + 0), raw_at(_3831).Load<uint>((_3834 + 3u) * 4 + 0)));
                float _3863 = sqrt(mad(_3817, _3817, mad(_3816, _3816, _3815 * _3815)));
                bool _3864 = 1.0f == asfloat(raw_at(_3831).Load<uint>(((min((_3818 + 16u), _3829) + _3828) >> 2u) * 4 + 0));
                float4 _3885 = array_at(min((_3758 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((mad(_3864 ? _3847.x : 64.0f, _469, _3864 ? _3847.z : 0.0f) * _3731.z) * _3863, (mad(_3864 ? _3847.y : 64.0f, _471, _3864 ? _3847.w : 0.0f) * _3731.w) * _3863, round(asfloat(raw_at(_3582).Load<uint>(((min((_3596 + 60u), _3580) + _3579) >> 2u) * 4 + 0)))));
                float _3891 = mad(_3885.x, 2.0f, -1.0f);
                float _3892 = _3777 * mad(_3885.y, 2.0f, -1.0f);
                float _3893 = _3777 * _3891;
                precise float _3894 = (-0.0f) - (_3760 * _3666);
                float _3895 = mad(_3894, _3891, 1.0f);
                precise float _3896 = (-0.0f) - _3892;
                float _3898 = mad(_3892, _3762, _3770);
                float _3899 = mad(_3893, _3762, _3771);
                precise float _3902 = (-0.0f) - _3893;
                float _3914 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_3902, _3893, mad(_3896, _3892, 1.0f)))), _3762, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_3778, _3771, mad(_3774, _3770, 1.0f))));
                float _3919 = rsqrt(mad(_3914, _3914, mad(_3899, _3899, _3898 * _3898)));
                precise float _3920 = (-0.0f) - mad(mad((-0.5f) + _3885.z, _3666, 0.5f), 2.0f, -1.0f);
                _3926 = _3895 * _3347;
                _3927 = _3895 * _3378;
                _3928 = _3895 * _3379;
                _3929 = mad(_3920, _3760, 1.0f) * _3344;
                _3930 = mad(0.5f * _3914, _3919, 0.5f);
                _3931 = mad(0.5f * _3899, _3919, 0.5f);
                _3932 = mad(0.5f * _3898, _3919, 0.5f);
            }
            uint _3935 = _95 >> 5u;
            uint _3939 = ByteAddressMask(_3935 + 7u, 4u);
            bool _3942 = int(_35.Load<uint>(_3939 * 4 + 0)) < int(0u);
            uint _3945 = min(_35.Load<uint>(_3939 * 4 + 0), 2097151u);
            uint _3950 = _3942 ? (_35.Load<uint>(_3939 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_3945, 4u) * 4 + 0);
            uint _3953 = min((_3942 ? 606783u : _35.Load<uint>(_3939 * 4 + 0)), 999999u);
            uint _3956 = (min(((_3405 << 7u) + 64u), (2147483584u - _3950)) + _3950) >> 2u;
            float4 _3969 = asfloat(uint4(raw_at(_3953).Load<uint>(_3956 * 4 + 0), raw_at(_3953).Load<uint>((_3956 + 1u) * 4 + 0), raw_at(_3953).Load<uint>((_3956 + 2u) * 4 + 0), raw_at(_3953).Load<uint>((_3956 + 3u) * 4 + 0)));
            float _3971 = _3969.y;
            float _3975 = clamp(_3691 * _3969.x, 0.0f, 1.0f);
            float _3977 = clamp(_3691 * _3971, 0.0f, 1.0f);
            float _3978 = _3977 + _3975;
            float _4138;
            float _4139;
            float _4140;
            float _4141;
            float _4142;
            float _4143;
            float _4144;
            if (!((0.0f < _3978) || (0.0f > _3978)))
            {
                _4138 = _3926;
                _4139 = _3927;
                _4140 = _3928;
                _4141 = _3929;
                _4142 = _3930;
                _4143 = _3931;
                _4144 = _3932;
            }
            else
            {
                float _3985 = mad(_3931, 2.0f, -1.0f);
                float _3988 = mad(_3932, 2.0f, -1.0f);
                float _3990 = clamp(max(1.0f, _3971) * _3691, 0.0f, 1.0f) * _3595;
                precise float _3991 = (-0.0f) - _3988;
                precise float _3993 = (-0.0f) - _3985;
                uint _3995 = _95 >> 5u;
                uint _3999 = ByteAddressMask(_3995 + 6u, 4u);
                uint2 _4005 = uint2(_35.Load<uint>(_3999 * 4 + 0), _35.Load<uint>((_3999 + 1u) * 4 + 0));
                uint _4006 = _4005.x;
                bool _4007 = int(_4006) < int(0u);
                uint _4010 = min((_4007 ? 606783u : _4006), 999999u);
                uint _4012 = min(_4006, 2097151u);
                uint _4018 = (_4007 ? (_4006 << 4u) : _39.Load<uint>(ByteAddressMask(_4012, 4u) * 4 + 0)) >> 2u;
                float3 _4028 = asfloat(uint3(raw_at(_4010).Load<uint>(_4018 * 4 + 0), raw_at(_4010).Load<uint>((_4018 + 1u) * 4 + 0), raw_at(_4010).Load<uint>((_4018 + 2u) * 4 + 0)));
                float _4029 = _4028.x;
                float _4030 = _4028.y;
                float _4031 = _4028.z;
                uint _4032 = _3405 << 7u;
                uint _4033 = _4005.y;
                bool _4034 = int(_4033) < int(0u);
                uint _4037 = min(_4033, 2097151u);
                uint _4042 = _4034 ? (_4033 << 4u) : _39.Load<uint>(ByteAddressMask(_4037, 4u) * 4 + 0);
                uint _4043 = 2147483584u - _4042;
                uint _4045 = min((_4034 ? 606783u : _4033), 999999u);
                uint _4048 = (min(_4032, _4043) + _4042) >> 2u;
                float4 _4061 = asfloat(uint4(raw_at(_4045).Load<uint>(_4048 * 4 + 0), raw_at(_4045).Load<uint>((_4048 + 1u) * 4 + 0), raw_at(_4045).Load<uint>((_4048 + 2u) * 4 + 0), raw_at(_4045).Load<uint>((_4048 + 3u) * 4 + 0)));
                float _4078 = sqrt(mad(_4031, _4031, mad(_4030, _4030, _4029 * _4029)));
                bool _4079 = 1.0f == asfloat(raw_at(_4045).Load<uint>(((min((_4032 + 16u), _4043) + _4042) >> 2u) * 4 + 0));
                float4 _4097 = array_at(min((_3758 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((mad(_4079 ? _4061.x : 64.0f, _469, _4079 ? _4061.z : 0.0f) * _3969.z) * _4078, (mad(_4079 ? _4061.y : 64.0f, _471, _4079 ? _4061.w : 0.0f) * _3969.w) * _4078, round(asfloat(raw_at(_3582).Load<uint>(((min((_3561 + 60u), _3580) + _3579) >> 2u) * 4 + 0)))));
                float _4103 = mad(_4097.x, 2.0f, -1.0f);
                float _4104 = _3990 * mad(_4097.y, 2.0f, -1.0f);
                float _4105 = _3990 * _4103;
                precise float _4106 = (-0.0f) - (_3975 * _3595);
                float _4107 = mad(_4106, _4103, 1.0f);
                precise float _4108 = (-0.0f) - _4104;
                float _4110 = mad(_4104, _3977, _3988);
                float _4111 = mad(_4105, _3977, _3985);
                precise float _4114 = (-0.0f) - _4105;
                float _4126 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_4114, _4105, mad(_4108, _4104, 1.0f)))), _3977, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_3993, _3985, mad(_3991, _3988, 1.0f))));
                float _4131 = rsqrt(mad(_4126, _4126, mad(_4111, _4111, _4110 * _4110)));
                precise float _4132 = (-0.0f) - mad(mad((-0.5f) + _4097.z, _3595, 0.5f), 2.0f, -1.0f);
                _4138 = _4107 * _3926;
                _4139 = _4107 * _3927;
                _4140 = _4107 * _3928;
                _4141 = mad(_4132, _3975, 1.0f) * _3929;
                _4142 = mad(0.5f * _4126, _4131, 0.5f);
                _4143 = mad(0.5f * _4111, _4131, 0.5f);
                _4144 = mad(0.5f * _4110, _4131, 0.5f);
            }
            uint _4147 = _95 >> 5u;
            uint _4151 = ByteAddressMask(_4147 + 7u, 4u);
            bool _4154 = int(_35.Load<uint>(_4151 * 4 + 0)) < int(0u);
            uint _4157 = min(_35.Load<uint>(_4151 * 4 + 0), 2097151u);
            uint _4162 = _4154 ? (_35.Load<uint>(_4151 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_4157, 4u) * 4 + 0);
            uint _4165 = min((_4154 ? 606783u : _35.Load<uint>(_4151 * 4 + 0)), 999999u);
            uint _4168 = (min(((_3459 << 7u) + 64u), (2147483584u - _4162)) + _4162) >> 2u;
            float4 _4181 = asfloat(uint4(raw_at(_4165).Load<uint>(_4168 * 4 + 0), raw_at(_4165).Load<uint>((_4168 + 1u) * 4 + 0), raw_at(_4165).Load<uint>((_4168 + 2u) * 4 + 0), raw_at(_4165).Load<uint>((_4168 + 3u) * 4 + 0)));
            float _4183 = _4181.y;
            float _4187 = clamp(_3691 * _4181.x, 0.0f, 1.0f);
            float _4189 = clamp(_3691 * _4183, 0.0f, 1.0f);
            float _4190 = _4189 + _4187;
            float _4350;
            float _4351;
            float _4352;
            float _4353;
            float _4354;
            float _4355;
            float _4356;
            if (!((0.0f < _4190) || (0.0f > _4190)))
            {
                _4350 = _4138;
                _4351 = _4139;
                _4352 = _4140;
                _4353 = _4141;
                _4354 = _4142;
                _4355 = _4143;
                _4356 = _4144;
            }
            else
            {
                float _4197 = mad(_4144, 2.0f, -1.0f);
                float _4200 = mad(_4143, 2.0f, -1.0f);
                precise float _4202 = (-0.0f) - _4197;
                float _4204 = clamp(max(1.0f, _4183) * _3691, 0.0f, 1.0f) * _3682;
                precise float _4205 = (-0.0f) - _4200;
                uint _4207 = _95 >> 5u;
                uint _4211 = ByteAddressMask(_4207 + 6u, 4u);
                uint2 _4217 = uint2(_35.Load<uint>(_4211 * 4 + 0), _35.Load<uint>((_4211 + 1u) * 4 + 0));
                uint _4218 = _4217.x;
                bool _4219 = int(_4218) < int(0u);
                uint _4222 = min((_4219 ? 606783u : _4218), 999999u);
                uint _4224 = min(_4218, 2097151u);
                uint _4230 = (_4219 ? (_4218 << 4u) : _39.Load<uint>(ByteAddressMask(_4224, 4u) * 4 + 0)) >> 2u;
                float3 _4240 = asfloat(uint3(raw_at(_4222).Load<uint>(_4230 * 4 + 0), raw_at(_4222).Load<uint>((_4230 + 1u) * 4 + 0), raw_at(_4222).Load<uint>((_4230 + 2u) * 4 + 0)));
                float _4241 = _4240.x;
                float _4242 = _4240.y;
                float _4243 = _4240.z;
                uint _4244 = _3459 << 7u;
                uint _4245 = _4217.y;
                bool _4246 = int(_4245) < int(0u);
                uint _4249 = min(_4245, 2097151u);
                uint _4254 = _4246 ? (_4245 << 4u) : _39.Load<uint>(ByteAddressMask(_4249, 4u) * 4 + 0);
                uint _4255 = 2147483584u - _4254;
                uint _4257 = min((_4246 ? 606783u : _4245), 999999u);
                uint _4260 = (min(_4244, _4255) + _4254) >> 2u;
                float4 _4273 = asfloat(uint4(raw_at(_4257).Load<uint>(_4260 * 4 + 0), raw_at(_4257).Load<uint>((_4260 + 1u) * 4 + 0), raw_at(_4257).Load<uint>((_4260 + 2u) * 4 + 0), raw_at(_4257).Load<uint>((_4260 + 3u) * 4 + 0)));
                float _4290 = sqrt(mad(_4243, _4243, mad(_4242, _4242, _4241 * _4241)));
                bool _4291 = 1.0f == asfloat(raw_at(_4257).Load<uint>(((min((_4244 + 16u), _4255) + _4254) >> 2u) * 4 + 0));
                float4 _4309 = array_at(min((_3758 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((mad(_4291 ? _4273.x : 64.0f, _469, _4291 ? _4273.z : 0.0f) * _4181.z) * _4290, (mad(_4291 ? _4273.y : 64.0f, _471, _4291 ? _4273.w : 0.0f) * _4181.w) * _4290, round(asfloat(raw_at(_3582).Load<uint>(((min((_3625 + 60u), _3580) + _3579) >> 2u) * 4 + 0)))));
                float _4315 = mad(_4309.x, 2.0f, -1.0f);
                float _4316 = _4204 * mad(_4309.y, 2.0f, -1.0f);
                float _4317 = _4204 * _4315;
                precise float _4318 = (-0.0f) - (_4187 * _3682);
                float _4319 = mad(_4318, _4315, 1.0f);
                precise float _4320 = (-0.0f) - _4316;
                float _4322 = mad(_4316, _4189, _4197);
                float _4323 = mad(_4317, _4189, _4200);
                precise float _4326 = (-0.0f) - _4317;
                float _4337 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_4326, _4317, mad(_4320, _4316, 1.0f)))), _4189, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_4205, _4200, mad(_4202, _4197, 1.0f))));
                float _4342 = rsqrt(mad(_4337, _4337, mad(_4323, _4323, _4322 * _4322)));
                precise float _4344 = (-0.0f) - mad(mad((-0.5f) + _4309.z, _3682, 0.5f), 2.0f, -1.0f);
                _4350 = _4319 * _4138;
                _4351 = _4319 * _4139;
                _4352 = _4319 * _4140;
                _4353 = mad(_4344, _4187, 1.0f) * _4141;
                _4354 = mad(0.5f * _4337, _4342, 0.5f);
                _4355 = mad(0.5f * _4323, _4342, 0.5f);
                _4356 = mad(0.5f * _4322, _4342, 0.5f);
            }
            uint _4359 = _95 >> 5u;
            uint _4363 = ByteAddressMask(_4359 + 7u, 4u);
            bool _4366 = int(_35.Load<uint>(_4363 * 4 + 0)) < int(0u);
            uint _4369 = min(_35.Load<uint>(_4363 * 4 + 0), 2097151u);
            uint _4374 = _4366 ? (_35.Load<uint>(_4363 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_4369, 4u) * 4 + 0);
            uint _4377 = min((_4366 ? 606783u : _35.Load<uint>(_4363 * 4 + 0)), 999999u);
            uint _4380 = (min(((_3423 << 7u) + 64u), (2147483584u - _4374)) + _4374) >> 2u;
            float4 _4393 = asfloat(uint4(raw_at(_4377).Load<uint>(_4380 * 4 + 0), raw_at(_4377).Load<uint>((_4380 + 1u) * 4 + 0), raw_at(_4377).Load<uint>((_4380 + 2u) * 4 + 0), raw_at(_4377).Load<uint>((_4380 + 3u) * 4 + 0)));
            float _4395 = _4393.y;
            float _4399 = clamp(_3691 * _4393.x, 0.0f, 1.0f);
            float _4401 = clamp(_3691 * _4395, 0.0f, 1.0f);
            float _4402 = _4401 + _4399;
            float _11531;
            float _11532;
            float _11533;
            float _11534;
            float _11535;
            float _11536;
            float _11537;
            if (!((0.0f < _4402) || (0.0f > _4402)))
            {
                _11531 = _4350;
                _11532 = _4351;
                _11533 = _4352;
                _11534 = _4353;
                _11535 = _4354;
                _11536 = _4355;
                _11537 = _4356;
            }
            else
            {
                float _4409 = mad(_4356, 2.0f, -1.0f);
                float _4410 = mad(_4355, 2.0f, -1.0f);
                precise float _4413 = (-0.0f) - _4409;
                float _4416 = clamp(max(1.0f, _4395) * _3691, 0.0f, 1.0f) * _3681;
                precise float _4417 = (-0.0f) - _4410;
                uint _4420 = _95 >> 5u;
                uint _4424 = ByteAddressMask(_4420 + 6u, 4u);
                uint2 _4430 = uint2(_35.Load<uint>(_4424 * 4 + 0), _35.Load<uint>((_4424 + 1u) * 4 + 0));
                uint _4431 = _4430.x;
                bool _4432 = int(_4431) < int(0u);
                uint _4435 = min((_4432 ? 606783u : _4431), 999999u);
                uint _4437 = min(_4431, 2097151u);
                uint _4443 = (_4432 ? (_4431 << 4u) : _39.Load<uint>(ByteAddressMask(_4437, 4u) * 4 + 0)) >> 2u;
                float3 _4453 = asfloat(uint3(raw_at(_4435).Load<uint>(_4443 * 4 + 0), raw_at(_4435).Load<uint>((_4443 + 1u) * 4 + 0), raw_at(_4435).Load<uint>((_4443 + 2u) * 4 + 0)));
                float _4454 = _4453.x;
                float _4455 = _4453.y;
                float _4456 = _4453.z;
                uint _4457 = _3423 << 7u;
                uint _4458 = _4430.y;
                bool _4459 = int(_4458) < int(0u);
                uint _4462 = min(_4458, 2097151u);
                uint _4467 = _4459 ? (_4458 << 4u) : _39.Load<uint>(ByteAddressMask(_4462, 4u) * 4 + 0);
                uint _4468 = 2147483584u - _4467;
                uint _4470 = min((_4459 ? 606783u : _4458), 999999u);
                uint _4473 = (min(_4457, _4468) + _4467) >> 2u;
                float4 _4486 = asfloat(uint4(raw_at(_4470).Load<uint>(_4473 * 4 + 0), raw_at(_4470).Load<uint>((_4473 + 1u) * 4 + 0), raw_at(_4470).Load<uint>((_4473 + 2u) * 4 + 0), raw_at(_4470).Load<uint>((_4473 + 3u) * 4 + 0)));
                float _4502 = sqrt(mad(_4456, _4456, mad(_4455, _4455, _4454 * _4454)));
                bool _4503 = 1.0f == asfloat(raw_at(_4470).Load<uint>(((min((_4457 + 16u), _4468) + _4467) >> 2u) * 4 + 0));
                float4 _4521 = array_at(min((_3758 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((mad(_4503 ? _4486.x : 64.0f, _469, _4503 ? _4486.z : 0.0f) * _4393.z) * _4502, (mad(_4503 ? _4486.y : 64.0f, _471, _4503 ? _4486.w : 0.0f) * _4393.w) * _4502, round(asfloat(raw_at(_3582).Load<uint>(((min((_3617 + 60u), _3580) + _3579) >> 2u) * 4 + 0)))));
                float _4527 = mad(_4521.x, 2.0f, -1.0f);
                float _4528 = _4416 * mad(_4521.y, 2.0f, -1.0f);
                float _4529 = _4416 * _4527;
                precise float _4530 = (-0.0f) - (_4399 * _3681);
                float _4531 = mad(_4530, _4527, 1.0f);
                precise float _4532 = (-0.0f) - _4528;
                float _4534 = mad(_4528, _4401, _4409);
                float _4535 = mad(_4529, _4401, _4410);
                precise float _4538 = (-0.0f) - _4529;
                float _4549 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_4538, _4529, mad(_4532, _4528, 1.0f)))), _4401, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_4417, _4410, mad(_4413, _4409, 1.0f))));
                float _4555 = rsqrt(mad(_4549, _4549, mad(_4535, _4535, _4534 * _4534)));
                precise float _4556 = (-0.0f) - mad(mad((-0.5f) + _4521.z, _3681, 0.5f), 2.0f, -1.0f);
                _11531 = _4531 * _4350;
                _11532 = _4531 * _4351;
                _11533 = _4531 * _4352;
                _11534 = mad(_4556, _4399, 1.0f) * _4353;
                _11535 = mad(0.5f * _4549, _4555, 0.5f);
                _11536 = mad(0.5f * _4535, _4555, 0.5f);
                _11537 = mad(0.5f * _4534, _4555, 0.5f);
            }
            _4562 = _11531;
            _4563 = _11532;
            _4564 = _11533;
            _4565 = _11534;
            _4566 = _11535;
            _4567 = _11536;
            _4568 = _11537;
        }
        float _4572 = max(0.00999999977648258209228515625f, clamp(mad(mad(asfloat(raw_at(_3582).Load<uint>(((min((_3625 + 80u), _3580) + _3579) >> 2u) * 4 + 0)), _3682, mad(asfloat(raw_at(_3582).Load<uint>(((min((_3617 + 80u), _3580) + _3579) >> 2u) * 4 + 0)), _3681, mad(asfloat(raw_at(_3582).Load<uint>(((min((_3596 + 80u), _3580) + _3579) >> 2u) * 4 + 0)), _3666, _3683))), mad(_3333, _2588, _3338), 0.4941176474094390869140625f), 0.0f, 1.0f));
        float _4576 = mad(_4567, 2.0f, -1.0f);
        float _4578 = _4566 + _4566;
        float4 _4584 = tex_at(min((asuint(_677.x) & 134217727u), 606782u)).SampleLevel(sampler_at(64u), float2(mad(0.99609375f, _469, 0.001953125f), mad(0.99609375f, _471, 0.001953125f)), 2.0f);
        float _4599 = mad(_4568, 2.0f, -1.0f);
        float _4600 = mad(_4584.y, -2.0f, 1.0f);
        float _4602 = mad(_4584.x, -2.0f, 1.0f);
        float _4606 = mad(mad(_4584.z, 2.0f, -1.0f), _2829, 1.0f - _2829);
        precise float _4607 = 1.0f / _4578;
        float _4610 = mad(_4578, _4606, mad(_4576, _4602 * _2829, _4599 * (_4600 * _2829)));
        float _4611 = _4610 * _4599;
        float _4612 = _4610 * _4576;
        precise float _4613 = _4611 * _4607;
        precise float _4616 = _4612 * _4607;
        precise float _4619 = (-0.0f) - _4600;
        float _4620 = mad(_4619, _2829, (_4611 == 0.0f) ? 0.0f : _4613);
        precise float _4621 = (-0.0f) - _4602;
        float _4622 = mad(_4621, _2829, (_4612 == 0.0f) ? 0.0f : _4616);
        float _4623 = _4610 - _4606;
        float _4628 = rsqrt(max(mad(_4623, _4623, mad(_4622, _4622, _4620 * _4620)), 1.1754943508222875079687365372222e-38f));
        float _4629 = _4628 * _4620;
        float _4630 = _4628 * _4622;
        precise float _4631 = (-0.0f) - _4629;
        precise float _4636 = (-0.0f) - _4630;
        float _4642 = sqrt(max(9.9999997473787516355514526367188e-05f, mad(_4636, _4630, mad(_4631, _4629, 1.0f))));
        float _4643 = mad(_4642, TEXCOORD_2.y, mad(_4630, TEXCOORD_4.y, _4629 * TEXCOORD_5.y));
        float _4644 = mad(_4642, TEXCOORD_2.x, mad(_4630, TEXCOORD_4.x, _4629 * TEXCOORD_5.x));
        float _4645 = mad(_4642, TEXCOORD_2.z, mad(_4630, TEXCOORD_4.z, _4629 * TEXCOORD_5.z));
        float _4650 = rsqrt(max(mad(_4645, _4645, mad(_4644, _4644, _4643 * _4643)), 1.1754943508222875079687365372222e-38f));
        precise float _4654 = _4572 * _570;
        _4655 = mad(_3332, _2588, _2583);
        _4656 = _4562;
        _4657 = _4563;
        _4658 = _4564;
        _4659 = _4565;
        _4660 = tex_at(min((asuint(_677.z) & 134217727u), 606782u)).Sample(sampler_at(64u), float2(mad(0.9921875f, _469, 0.00390625f), mad(0.9921875f, _471, 0.00390625f))).x;
        _4661 = _4572;
        _4662 = _4645 * _4650;
        _4663 = _4644 * _4650;
        _4664 = _4643 * _4650;
        _4665 = _4654;
    }
    if (!(!_596))
    {
        uint _4675 = uint(gl_FragCoord.x);
        uint _4678 = _95 >> 5u;
        uint _4679 = _4678 << 2u;
        uint _4682 = ByteAddressMask(_4678 + 1u, 4u);
        uint4 _4688 = uint4(_35.Load<uint>(_4682 * 4 + 0), _548, _548, _35.Load<uint>((_4682 + 3u) * 4 + 0));
        uint _4689 = _4688.x;
        bool _4690 = int(_4689) < int(0u);
        uint _4693 = min((_4690 ? 606783u : _4689), 999999u);
        uint _4695 = min(_4689, 2097151u);
        uint _4702 = (48u + (_4690 ? (_4689 << 4u) : _39.Load<uint>(ByteAddressMask(_4695, 4u) * 4 + 0))) >> 2u;
        float2 _4709 = asfloat(uint2(raw_at(_4693).Load<uint>(_4702 * 4 + 0), raw_at(_4693).Load<uint>((_4702 + 1u) * 4 + 0)));
        uint _4713 = _4688.w;
        bool _4714 = int(_4713) < int(0u);
        uint _4717 = min(_4713, 2097151u);
        uint _4722 = _4714 ? (_4713 << 4u) : _39.Load<uint>(ByteAddressMask(_4717, 4u) * 4 + 0);
        uint _4725 = min((_4714 ? 606783u : _4713), 999999u);
        uint _4732 = asuint(asfloat(raw_at(_4725).Load<uint>(((min((((uint(int(8.0f * _471)) << 3u) + uint(int(8.0f * _469))) << 2u), (2147483584u - _4722)) + _4722) >> 2u) * 4 + 0)));
        uint _4735 = ByteAddressMask(_4678 + 5u, 4u);
        bool _4738 = int(_35.Load<uint>(_4735 * 4 + 0)) < int(0u);
        uint _4741 = min((_4738 ? 606783u : _35.Load<uint>(_4735 * 4 + 0)), 999999u);
        uint _4743 = min(_35.Load<uint>(_4735 * 4 + 0), 2097151u);
        uint _4751 = (68u + (_4738 ? (_35.Load<uint>(_4735 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_4743, 4u) * 4 + 0))) >> 2u;
        float2 _4758 = asfloat(uint2(raw_at(_4741).Load<uint>(_4751 * 4 + 0), raw_at(_4741).Load<uint>((_4751 + 1u) * 4 + 0)));
        float _4759 = _4758.x;
        float _4760 = _4758.y;
        uint _4763 = ByteAddressMask(_4678 + 10u, 4u);
        bool _4766 = int(_35.Load<uint>(_4763 * 4 + 0)) < int(0u);
        uint _4770 = min((_4766 ? 606783u : _35.Load<uint>(_4763 * 4 + 0)), 999999u);
        float _4780 = _462 - _4709.x;
        float _4782 = 0.015625f * _4780;
        float _4783 = mad(-0.015625f, _465 - _4709.y, 1.0f);
        float _4784 = 0.0041666668839752674102783203125f * _4759;
        float _4788 = 0.007407407276332378387451171875f * _4760;
        float _4791 = frac(_4783);
        uint _4794 = uint(_4784);
        precise float _4796 = (-0.0f) - floor(_4782);
        precise float _4800 = 1.0f / float(_4794);
        precise float _4801 = 4294966784.0f * _4800;
        uint _4803 = uint(_4801);
        _4805 _4806;
        umul_wide(_4803, (-_4794) * _4803, _4806._m1, _4806._m0);
        _4805 _4812;
        umul_wide(_4675, _4803 + uint2(_4806._m1, _4806._m0).x, _4812._m1, _4812._m0);
        uint _4818 = _4675 - (uint2(_4812._m1, _4812._m0).x * _4794);
        uint _4821 = (_4794 <= _4818) ? (_4818 - _4794) : _4818;
        uint _4822 = _4732 & 255u;
        float _4826 = float(int(_4822 << 8u));
        uint _4828 = asuint(_4826 * _4783);
        uint _4830 = asuint(_4826 * _4782);
        uint _4832 = QuadReadLaneAt(_4828, 0u);
        uint _4833 = QuadReadLaneAt(_4828, 2u);
        uint _4834 = QuadReadLaneAt(_4828, 1u);
        uint _4835 = QuadReadLaneAt(_4830, 0u);
        uint _4836 = QuadReadLaneAt(_4830, 2u);
        uint _4837 = QuadReadLaneAt(_4830, 1u);
        float _4839 = asfloat(_4832);
        float _4840 = asfloat(_4833) - _4839;
        float _4842 = asfloat(_4834) - _4839;
        float _4844 = asfloat(_4835);
        float _4845 = asfloat(_4836) - _4844;
        float _4847 = asfloat(_4837) - _4844;
        uint _4851 = 8u & 31u;
        float _4855 = mad(_4845, _4845, _4840 * _4840);
        float _4856 = mad(_4847, _4847, _4842 * _4842);
        float _4861 = log2(max(_4856, _4855));
        precise float _4862 = _4861 - log2(min(_4856, _4855));
        float _4869 = float(int(uint(int(max(0.0f, mad(0.5f, _4861, asfloat(uint2(_548, raw_at(_4770).Load<uint>(((((_4766 ? (_35.Load<uint>(_4763 * 4 + 0) << 4u) : 0u) + 16u) >> 2u) + 1u) * 4 + 0))).y - min(2.0f, _4862 * 0.5f)))))));
        uint _4870 = uint(_4869);
        uint _4871 = 31u & _4870;
        float _4877 = float(int(_4822 >> _4871));
        precise float _4880 = (-8.0f) + log2(_4826);
        uint _4885 = ((_4869 < _4880) && (_4822 != 255u)) ? _4870 : 15u;
        uint _4920;
        if (!(uint(0.00208333344198763370513916015625f * _4759) == ((_4794 <= _4821) ? (_4821 - _4794) : _4821)))
        {
            _4920 = 0u;
        }
        else
        {
            uint _4888 = uint(_4788);
            uint _4889 = uint(gl_FragCoord.y);
            precise float _4892 = 1.0f / float(_4888);
            precise float _4893 = 4294966784.0f * _4892;
            uint _4894 = uint(_4893);
            _4805 _4896;
            umul_wide(_4894, (-_4888) * _4894, _4896._m1, _4896._m0);
            _4805 _4902;
            umul_wide(_4889, _4894 + uint2(_4896._m1, _4896._m0).x, _4902._m1, _4902._m0);
            uint _4908 = _4889 - (uint2(_4902._m1, _4902._m0).x * _4888);
            uint _4911 = (_4888 <= _4908) ? (_4908 - _4888) : _4908;
            _4920 = (uint(0.0037037036381661891937255859375f * _4760) == ((_4888 <= _4911) ? (_4911 - _4888) : _4911)) ? 4294967295u : 0u;
        }
        if (!(!((4294967295u == _4920) && (15u != _4885))))
        {
            uint _4930 = asuint(_4784);
            uint _4931 = asuint(_4788);
            precise float _4935 = 1.0f / _4788;
            uint _4936 = asuint(_4935);
            uint _4939 = (_4931 & 8388607u) | 8388608u;
            uint _4942 = 23u & 31u;
            uint _4965 = _4936 - uint(int(round(float(int(_4939 * ((_4936 & 8388607u) | 8388608u))) * ((asfloat(_4936 & 2147483647u) * asfloat(_4931 & 2139095040u)) * 1.1920928955078125e-07f))));
            uint _4969 = (_4939 * ((_4965 & 8388607u) | 8388608u)) << 1u;
            precise float _4983 = 1.0f / _4784;
            uint _4984 = asuint(_4983);
            uint _4986 = (_4930 & 8388607u) | 8388608u;
            uint _4988 = 23u & 31u;
            uint _5007 = _4984 - uint(int(round(float(int(_4986 * ((_4984 & 8388607u) | 8388608u))) * ((asfloat(_4984 & 2147483647u) * asfloat(_4930 & 2139095040u)) * 1.1920928955078125e-07f))));
            uint _5011 = (_4986 * ((_5007 & 8388607u) | 8388608u)) << 1u;
            store_at(min((asuint(_553.x) & 134217727u), 606782u), uint2(uint((gl_FragCoord.x == 0.0f) ? 0.0f : (gl_FragCoord.x * asfloat(((spvBitfieldUExtract(_4930, _4988, min((8u & 31u), (32u - _4988))) - 1u) <= 250u) ? ((_5007 - uint(int(_5011) > int(_4986))) + uint(int(_5011) < int(-_4986))) : _4984))), uint((gl_FragCoord.y == 0.0f) ? 0.0f : (gl_FragCoord.y * asfloat(((spvBitfieldUExtract(_4931, _4942, min((8u & 31u), (32u - _4942))) - 1u) <= 250u) ? ((_4965 - uint(int(_4969) > int(_4939))) + uint(int(_4969) < int(-_4939))) : _4936)))), asfloat(1u + (((1048320u & (uint(float(int(uint(int(mad(_4877, (_4791 >= 1.0f) ? 0.999999940395355224609375f : _4791, float(int(spvBitfieldUExtract(_4732, _4851, min((12u & 31u), (32u - _4851))) >> _4871)))))))) << 8u)) | (uint(float(int(uint(int(mad(_4877, mad(0.015625f, _4780, _4796), float(int((_4732 >> 20u) >> _4871)))))))) << 20u)) | (255u & _4885))).xxxx);
        }
    }
    uint _5040 = asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 4u), _144) + _143) >> 2u) * 4 + 0)));
    uint _5042 = asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 16u), _144) + _143) >> 2u) * 4 + 0)));
    uint _5043 = asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 20u), _144) + _143) >> 2u) * 4 + 0)));
    uint _5044 = asuint(asfloat(raw_at(_133).Load<uint>(((min(_101, _144) + _143) >> 2u) * 4 + 0)));
    uint _5045 = _336 >> 5u;
    uint _5049 = ByteAddressMask(_5045 + 1u, 4u);
    bool _5052 = int(_35.Load<uint>(_5049 * 4 + 0)) < int(0u);
    uint _5055 = _5052 ? (_35.Load<uint>(_5049 * 4 + 0) << 4u) : 0u;
    uint _5056 = min((_5052 ? 606783u : _35.Load<uint>(_5049 * 4 + 0)), 999999u);
    uint _5059 = (_5055 + 32u) >> 2u;
    float4 _5072 = asfloat(uint4(raw_at(_5056).Load<uint>(_5059 * 4 + 0), raw_at(_5056).Load<uint>((_5059 + 1u) * 4 + 0), raw_at(_5056).Load<uint>((_5059 + 2u) * 4 + 0), raw_at(_5056).Load<uint>((_5059 + 3u) * 4 + 0)));
    precise float _5077 = (-0.800000011920928955078125f) + _571;
    float _5081 = clamp(mad(-5.0f, _5077, 1.0f), 0.0f, 1.0f);
    bool _5082 = _5072.x == 1.0f;
    bool _5083 = _5072.y == 1.0f;
    bool _5084 = _5072.z == 1.0f;
    bool _5085 = _5072.w == 1.0f;
    float4 _5095 = tex_at(min((_5042 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5082 ? _411 : _392, _5082 ? _389 : _395));
    float _5097 = _5095.z;
    float4 _5105 = tex_at(min((_5044 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5083 ? _411 : _392, _5083 ? _389 : _395));
    float _5107 = _5105.z;
    float4 _5115 = tex_at(min((_5043 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5084 ? _411 : _392, _5084 ? _389 : _395));
    float _5117 = _5115.z;
    float4 _5128 = tex_at(min((_5040 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5085 ? _411 : _392, _5085 ? _389 : _395));
    float _5130 = _5128.z;
    float4 _5157 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 12u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).SampleLevel(sampler_at(64u), float2(_469, _471), 0.0f);
    float _5159 = _5157.x;
    float _5161 = rsqrt(max(mad(TEXCOORD_7.z, TEXCOORD_7.z, mad(TEXCOORD_7.x, TEXCOORD_7.x, TEXCOORD_7.y * TEXCOORD_7.y)), 1.1754943508222875079687365372222e-38f));
    uint _5163 = (_5055 + 256u) >> 2u;
    float4 _5176 = asfloat(uint4(raw_at(_5056).Load<uint>(_5163 * 4 + 0), raw_at(_5056).Load<uint>((_5163 + 1u) * 4 + 0), raw_at(_5056).Load<uint>((_5163 + 2u) * 4 + 0), raw_at(_5056).Load<uint>((_5163 + 3u) * 4 + 0)));
    uint _5183 = (_5055 + 272u) >> 2u;
    float4 _5196 = asfloat(uint4(raw_at(_5056).Load<uint>(_5183 * 4 + 0), raw_at(_5056).Load<uint>((_5183 + 1u) * 4 + 0), raw_at(_5056).Load<uint>((_5183 + 2u) * 4 + 0), raw_at(_5056).Load<uint>((_5183 + 3u) * 4 + 0)));
    uint _5203 = (_5055 + 208u) >> 2u;
    float4 _5216 = asfloat(uint4(raw_at(_5056).Load<uint>(_5203 * 4 + 0), raw_at(_5056).Load<uint>((_5203 + 1u) * 4 + 0), raw_at(_5056).Load<uint>((_5203 + 2u) * 4 + 0), raw_at(_5056).Load<uint>((_5203 + 3u) * 4 + 0)));
    uint _5223 = (_5055 + 224u) >> 2u;
    float4 _5236 = asfloat(uint4(raw_at(_5056).Load<uint>(_5223 * 4 + 0), raw_at(_5056).Load<uint>((_5223 + 1u) * 4 + 0), raw_at(_5056).Load<uint>((_5223 + 2u) * 4 + 0), raw_at(_5056).Load<uint>((_5223 + 3u) * 4 + 0)));
    float _5237 = _5236.x;
    float _5238 = _5236.y;
    float _5239 = _5236.z;
    float _5240 = _5236.w;
    uint _5243 = (_5055 + 240u) >> 2u;
    float4 _5256 = asfloat(uint4(raw_at(_5056).Load<uint>(_5243 * 4 + 0), raw_at(_5056).Load<uint>((_5243 + 1u) * 4 + 0), raw_at(_5056).Load<uint>((_5243 + 2u) * 4 + 0), raw_at(_5056).Load<uint>((_5243 + 3u) * 4 + 0)));
    uint _5261 = _95 >> 5u;
    uint _5265 = ByteAddressMask(_5261 + 2u, 4u);
    bool _5268 = int(_35.Load<uint>(_5265 * 4 + 0)) < int(0u);
    uint _5271 = min((_5268 ? 606783u : _35.Load<uint>(_5265 * 4 + 0)), 999999u);
    uint _5273 = min(_35.Load<uint>(_5265 * 4 + 0), 2097151u);
    float _5282 = asfloat(raw_at(_5271).Load<uint>(((_5268 ? (_35.Load<uint>(_5265 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_5273, 4u) * 4 + 0)) >> 2u) * 4 + 0));
    float _5284 = rsqrt(max(mad(TEXCOORD_6.z, TEXCOORD_6.z, mad(TEXCOORD_6.x, TEXCOORD_6.x, TEXCOORD_6.y * TEXCOORD_6.y)), 1.1754943508222875079687365372222e-38f));
    float _5285 = _5284 * TEXCOORD_6.y;
    precise float _5286 = 1.0f - _5282;
    precise float _5287 = _5097 - _5176.x;
    precise float _5288 = _5107 - _5176.y;
    precise float _5289 = _5117 - _5176.z;
    precise float _5292 = _5256.x * _5287;
    precise float _5293 = _5256.y * _5288;
    precise float _5294 = _5256.z * _5289;
    precise float _5296 = _5130 - _5176.w;
    precise float _5301 = _5256.w * _5296;
    precise float _5302 = max(0.00999999977648258209228515625f, _5292) * _580;
    precise float _5303 = max(0.00999999977648258209228515625f, _5293) * _579;
    precise float _5304 = max(0.00999999977648258209228515625f, _5294) * _584;
    precise float _5305 = _4665 * _571;
    precise float _5307 = _5302 * _5081;
    float _5308 = clamp(_5307, 0.0f, 1.0f);
    precise float _5309 = _5303 * _5081;
    float _5310 = clamp(_5309, 0.0f, 1.0f);
    precise float _5311 = _5304 * _5081;
    float _5312 = clamp(_5311, 0.0f, 1.0f);
    precise float _5313 = (-0.20000000298023223876953125f) + _5196.z;
    precise float _5314 = max(0.00999999977648258209228515625f, _5301) * _588;
    precise float _5315 = (-0.20000000298023223876953125f) + _5196.w;
    precise float _5316 = (-0.20000000298023223876953125f) + _5196.x;
    precise float _5319 = (-0.20000000298023223876953125f) + _5196.y;
    precise float _5320 = _5314 * _5081;
    float _5321 = clamp(_5320, 0.0f, 1.0f);
    precise float _5322 = 1.75438594818115234375f * _5315;
    precise float _5324 = 1.75438594818115234375f * _5316;
    precise float _5326 = 1.75438594818115234375f * _5313;
    precise float _5328 = 1.75438594818115234375f * _5319;
    precise float _5336 = 1.0f / max(max(max(max(_5308, _5310), _5312), _5321), _5305);
    float _5337 = 0.0199999995529651641845703125f * _5240;
    precise float _5340 = _5310 * _5336;
    precise float _5343 = _5308 * _5336;
    precise float _5346 = _5321 * _5336;
    precise float _5349 = _5312 * _5336;
    precise float _5352 = _5305 * _5336;
    precise float _5358 = log2((_5310 == 0.0f) ? 0.0f : _5340) * mad(-19.0f, clamp(_5328, 0.0f, 1.0f), 20.0f);
    precise float _5361 = log2((_5312 == 0.0f) ? 0.0f : _5349) * mad(-19.0f, clamp(_5326, 0.0f, 1.0f), 20.0f);
    precise float _5363 = log2((_5321 == 0.0f) ? 0.0f : _5346) * mad(-19.0f, clamp(_5322, 0.0f, 1.0f), 20.0f);
    precise float _5369 = log2((_5308 == 0.0f) ? 0.0f : _5343) * mad(-19.0f, clamp(_5324, 0.0f, 1.0f), 20.0f);
    precise float _5376 = 10.0f * log2((_5305 == 0.0f) ? 0.0f : _5352);
    precise float _5380 = (-0.001000000047497451305389404296875f) + exp2(_5361);
    precise float _5383 = (-0.001000000047497451305389404296875f) + exp2(_5369);
    precise float _5385 = (-0.001000000047497451305389404296875f) + exp2(_5358);
    precise float _5386 = (-0.001000000047497451305389404296875f) + exp2(_5363);
    precise float _5387 = _5383 + _5385;
    float _5389 = rsqrt(max(mad(TEXCOORD_2.z, TEXCOORD_2.z, mad(TEXCOORD_2.x, TEXCOORD_2.x, TEXCOORD_2.y * TEXCOORD_2.y)), 1.1754943508222875079687365372222e-38f));
    precise float _5390 = _5380 + _5386;
    precise float _5391 = (-0.001000000047497451305389404296875f) + exp2(_5376);
    float _5395 = rsqrt(max(mad(TEXCOORD_4.z, TEXCOORD_4.z, mad(TEXCOORD_4.x, TEXCOORD_4.x, TEXCOORD_4.y * TEXCOORD_4.y)), 1.1754943508222875079687365372222e-38f));
    precise float _5396 = _5387 + _5390;
    float _5399 = 0.0199999995529651641845703125f * _5237;
    precise float _5400 = _5391 + _5396;
    float _5401 = _5389 * TEXCOORD_2.z;
    float _5403 = _5389 * TEXCOORD_2.y;
    precise float _5404 = 1.0f / _5400;
    float _5405 = 0.0199999995529651641845703125f * _5238;
    float _5410 = _5389 * TEXCOORD_2.x;
    float _5412 = rsqrt(max(mad(TEXCOORD_5.z, TEXCOORD_5.z, mad(TEXCOORD_5.x, TEXCOORD_5.x, TEXCOORD_5.y * TEXCOORD_5.y)), 1.1754943508222875079687365372222e-38f));
    precise float _5413 = _5385 * _5404;
    float _5416 = clamp((_5385 == 0.0f) ? 0.0f : _5413, 0.0f, 1.0f);
    precise float _5417 = _5383 * _5404;
    float _5420 = clamp((_5383 == 0.0f) ? 0.0f : _5417, 0.0f, 1.0f);
    precise float _5421 = _5386 * _5404;
    float _5424 = clamp((_5386 == 0.0f) ? 0.0f : _5421, 0.0f, 1.0f);
    precise float _5425 = _5380 * _5404;
    float _5428 = clamp((_5380 == 0.0f) ? 0.0f : _5425, 0.0f, 1.0f);
    float _5430 = rsqrt(max(mad(TEXCOORD_8.z, TEXCOORD_8.z, mad(TEXCOORD_8.x, TEXCOORD_8.x, TEXCOORD_8.y * TEXCOORD_8.y)), 1.1754943508222875079687365372222e-38f));
    float _5441 = rsqrt(max(mad(TEXCOORD_8.z, TEXCOORD_8.z, mad(TEXCOORD_10.x, TEXCOORD_10.x, TEXCOORD_10.y * TEXCOORD_10.y)), 1.1754943508222875079687365372222e-38f));
    float _5447 = 0.0199999995529651641845703125f * _5239;
    precise float _5448 = (-0.0f) - _5286;
    float _5450 = _5412 * TEXCOORD_5.y;
    float _5453 = _5412 * TEXCOORD_5.z;
    float _5455 = mad(_5448, _5159, 1.0f) * TEXCOORD_15;
    float _5458 = _5412 * TEXCOORD_5.x;
    float _5459 = _5395 * TEXCOORD_4.z;
    float _5460 = _5395 * TEXCOORD_4.y;
    float _5461 = _5395 * TEXCOORD_4.x;
    float _5462 = _5430 * TEXCOORD_8.y;
    float _5463 = _5430 * TEXCOORD_8.x;
    float _5464 = _5441 * TEXCOORD_10.y;
    float _5465 = _5161 * TEXCOORD_7.y;
    float _5466 = _5284 * TEXCOORD_6.x;
    float _5467 = mad(_5428, _5447, mad(_5424, _5337, mad(_5420, _5399, _5416 * _5405))) * _5455;
    float _5468 = _5441 * TEXCOORD_10.x;
    float _5469 = _5161 * TEXCOORD_7.z;
    float _5470 = _5161 * TEXCOORD_7.x;
    float _5471 = _5284 * TEXCOORD_6.z;
    precise float _5472 = _5286 * _5159;
    precise float _5473 = _5391 * _5404;
    float _5596;
    float _5597;
    float _5598;
    float _5599;
    if (0.0f < _5467)
    {
        uint _5478 = _336 >> 5u;
        uint _5482 = ByteAddressMask(_5478 + 1u, 4u);
        bool _5485 = int(_35.Load<uint>(_5482 * 4 + 0)) < int(0u);
        uint _5489 = min((_5485 ? 606783u : _35.Load<uint>(_5482 * 4 + 0)), 999999u);
        uint _5492 = ((_5485 ? (_35.Load<uint>(_5482 * 4 + 0) << 4u) : 0u) + 208u) >> 2u;
        float4 _5505 = asfloat(uint4(raw_at(_5489).Load<uint>(_5492 * 4 + 0), raw_at(_5489).Load<uint>((_5492 + 1u) * 4 + 0), raw_at(_5489).Load<uint>((_5492 + 2u) * 4 + 0), raw_at(_5489).Load<uint>((_5492 + 3u) * 4 + 0)));
        precise float _5516 = 1.0f / min(-1.0f, _5430 * TEXCOORD_8.z);
        precise float _5519 = _5463 * _5516;
        float _5521 = (_5463 == 0.0f) ? 0.0f : _5519;
        precise float _5522 = _5468 * _5516;
        float _5524 = (_5468 == 0.0f) ? 0.0f : _5522;
        precise float _5525 = _5462 * _5516;
        float _5527 = (_5462 == 0.0f) ? 0.0f : _5525;
        precise float _5528 = _5464 * _5516;
        float _5530 = (_5464 == 0.0f) ? 0.0f : _5528;
        float _5531 = mad(_5428, _5505.z * _5447, mad(_5424, _5505.w * _5337, mad(_5420, _5505.x * _5399, _5416 * (_5505.y * _5405)))) * _5455;
        float _5532 = mad(_5530, _5531, _395);
        float _5533 = mad(_5527, _5531, _389);
        float _5534 = mad(_5524, _5531, _392);
        float _5535 = mad(_5521, _5531, _411);
        float _5580 = 0.699999988079071044921875f * _5467;
        float _5587 = 1.0f - mad(tex_at(min((_5040 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5085 ? _5535 : _5534, _5085 ? _5533 : _5532)).z, _5424, mad(tex_at(min((_5043 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5084 ? _5535 : _5534, _5084 ? _5533 : _5532)).z, _5428, mad(tex_at(min((_5044 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5083 ? _5535 : _5534, _5083 ? _5533 : _5532)).z, _5416, tex_at(min((_5042 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5082 ? _5535 : _5534, _5082 ? _5533 : _5532)).z * _5420)));
        precise float _5588 = (-0.0f) - (_5580 * _5530);
        precise float _5590 = (-0.0f) - (_5580 * _5524);
        precise float _5592 = (-0.0f) - (_5580 * _5527);
        precise float _5594 = (-0.0f) - (_5580 * _5521);
        _5596 = mad(_5594, _5587, _5535);
        _5597 = mad(_5592, _5587, _5533);
        _5598 = mad(_5590, _5587, _5534);
        _5599 = mad(_5588, _5587, _5532);
    }
    else
    {
        _5596 = _411;
        _5597 = _389;
        _5598 = _392;
        _5599 = _395;
    }
    uint _5600 = _336 >> 5u;
    uint _5604 = ByteAddressMask(_5600 + 1u, 4u);
    bool _5607 = int(_35.Load<uint>(_5604 * 4 + 0)) < int(0u);
    uint _5611 = min((_5607 ? 606783u : _35.Load<uint>(_5604 * 4 + 0)), 999999u);
    float _5622 = ddx_fine(_5596);
    float _5623 = ddx_fine(_5597);
    float _5624 = ddx_fine(_5598);
    float _5625 = ddx_fine(_5599);
    float _5626 = ddy_fine(_5596);
    float _5627 = ddy_fine(_5597);
    float _5628 = ddy_fine(_5598);
    float _5629 = ddy_fine(_5599);
    float _5632;
    float _5633;
    if (asfloat(uint4(_548, _548, _548, raw_at(_5611).Load<uint>(((((_5607 ? (_35.Load<uint>(_5604 * 4 + 0) << 4u) : 0u) + 112u) >> 2u) + 3u) * 4 + 0))).w <= 1.0f)
    {
        _5632 = _449;
        _5633 = _448;
    }
    else
    {
        _5632 = mad(0.9921875f, _449, 0.00390625f);
        _5633 = mad(0.9921875f, _448, 0.00390625f);
    }
    uint _5634 = asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 64u), _144) + _143) >> 2u) * 4 + 0)));
    uint _5635 = _336 >> 5u;
    uint _5639 = ByteAddressMask(_5635 + 1u, 4u);
    bool _5642 = int(_35.Load<uint>(_5639 * 4 + 0)) < int(0u);
    uint _5646 = min((_5642 ? 606783u : _35.Load<uint>(_5639 * 4 + 0)), 999999u);
    uint _5661;
    uint _5662;
    if (asfloat(uint4(_548, _548, _548, raw_at(_5646).Load<uint>(((((_5642 ? (_35.Load<uint>(_5639 * 4 + 0) << 4u) : 0u) + 112u) >> 2u) + 3u) * 4 + 0))).w <= 0.0f)
    {
        _5661 = min((_5634 & 134217727u), 606782u);
        _5662 = 67u;
    }
    else
    {
        _5661 = min((_5634 & 134217727u), 606782u);
        _5662 = 64u;
    }
    uint _5663 = asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 24u), _144) + _143) >> 2u) * 4 + 0)));
    float4 _5670 = tex_at(_5661).Sample(sampler_at(_5662), float2(_5633, _5632));
    float _5672 = _5670.x;
    float _5673 = _5670.y;
    float _5674 = _5670.z;
    precise float _5681 = 2.400000095367431640625f * log2(0.947867333889007568359375f * (0.054999999701976776123046875f + COLOR.x));
    float _5684 = (0.040449999272823333740234375f < COLOR.x) ? exp2(_5681) : (0.077399380505084991455078125f * COLOR.x);
    precise float _5691 = 2.400000095367431640625f * log2(0.947867333889007568359375f * (0.054999999701976776123046875f + COLOR.y));
    float _5694 = (0.040449999272823333740234375f < COLOR.y) ? exp2(_5691) : (0.077399380505084991455078125f * COLOR.y);
    precise float _5701 = 2.400000095367431640625f * log2(0.947867333889007568359375f * (0.054999999701976776123046875f + COLOR.z));
    float _5704 = (0.040449999272823333740234375f < COLOR.z) ? exp2(_5701) : (0.077399380505084991455078125f * COLOR.z);
    precise float _5705 = 1.0f - _566;
    precise float _5706 = TEXCOORD_3.y * TEXCOORD_3.y;
    precise float _5707 = 1.0f - _568;
    precise float _5709 = _5420 * _5705;
    precise float _5712 = _5428 * _5707;
    float _5714 = mad(TEXCOORD_3.z, TEXCOORD_3.z, mad(TEXCOORD_3.x, TEXCOORD_3.x, _5706));
    precise float _5715 = 1.0f - _565;
    precise float _5716 = 1.0f - _567;
    float _5718 = rsqrt(_5714);
    float _5720 = clamp(mad(-0.20000000298023223876953125f, (-10.0f) + _600, 1.0f), 0.0f, 1.0f);
    uint _5721 = _336 >> 5u;
    uint _5725 = ByteAddressMask(_5721 + 1u, 4u);
    bool _5728 = int(_35.Load<uint>(_5725 * 4 + 0)) < int(0u);
    uint _5731 = _5728 ? (_35.Load<uint>(_5725 * 4 + 0) << 4u) : 0u;
    uint _5732 = min((_5728 ? 606783u : _35.Load<uint>(_5725 * 4 + 0)), 999999u);
    uint _5742 = (_5731 + 528u) >> 2u;
    float2 _5749 = asfloat(uint2(raw_at(_5732).Load<uint>(_5742 * 4 + 0), raw_at(_5732).Load<uint>((_5742 + 1u) * 4 + 0)));
    uint _5754 = (_5731 + 544u) >> 2u;
    float2 _5761 = asfloat(uint2(raw_at(_5732).Load<uint>(_5754 * 4 + 0), raw_at(_5732).Load<uint>((_5754 + 1u) * 4 + 0)));
    uint _5766 = (_5731 + 560u) >> 2u;
    float2 _5773 = asfloat(uint2(raw_at(_5732).Load<uint>(_5766 * 4 + 0), raw_at(_5732).Load<uint>((_5766 + 1u) * 4 + 0)));
    uint _5778 = (_5731 + 576u) >> 2u;
    float4 _5791 = asfloat(uint4(raw_at(_5732).Load<uint>(_5778 * 4 + 0), raw_at(_5732).Load<uint>((_5778 + 1u) * 4 + 0), raw_at(_5732).Load<uint>((_5778 + 2u) * 4 + 0), raw_at(_5732).Load<uint>((_5778 + 3u) * 4 + 0)));
    precise float _5798 = _5416 * _5715;
    precise float _5799 = _5424 * _5716;
    float _5801 = clamp(mad(_5428, _568, mad(_5424, _567, mad(_5420, _566, _5416 * _565))) + clamp((_5391 == 0.0f) ? 0.0f : _5473, 0.0f, 1.0f), 0.0f, 1.0f);
    precise float _5802 = TEXCOORD_3.x * _5718;
    float _5804 = (TEXCOORD_3.x == 0.0f) ? 0.0f : _5802;
    precise float _5805 = TEXCOORD_3.y * _5718;
    float _5807 = (TEXCOORD_3.y == 0.0f) ? 0.0f : _5805;
    precise float _5808 = TEXCOORD_3.z * _5718;
    float _5810 = (TEXCOORD_3.z == 0.0f) ? 0.0f : _5808;
    bool _5811 = 1.0f > _5801;
    float _6388;
    float _6389;
    float _6390;
    float _6391;
    float _6392;
    float _6393;
    float _6394;
    float _6395;
    float _6396;
    float _6397;
    float _6398;
    if (!(_5811 && (0.0f < _5709)))
    {
        _6388 = 0.0f;
        _6389 = 0.0f;
        _6390 = 0.0f;
        _6391 = 0.0f;
        _6392 = 0.0f;
        _6393 = 0.0f;
        _6394 = 0.0f;
        _6395 = 0.0f;
        _6396 = 0.0f;
        _6397 = 0.0f;
        _6398 = 0.0f;
    }
    else
    {
        uint _5828 = _336 >> 5u;
        uint _5832 = ByteAddressMask(_5828 + 1u, 4u);
        bool _5835 = int(_35.Load<uint>(_5832 * 4 + 0)) < int(0u);
        uint _5838 = _5835 ? (_35.Load<uint>(_5832 * 4 + 0) << 4u) : 0u;
        uint _5839 = min((_5835 ? 606783u : _35.Load<uint>(_5832 * 4 + 0)), 999999u);
        float _5846 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 352u) >> 2u) * 4 + 0));
        float4 _5854 = tex_at(min((_5042 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5082 ? _5596 : _5598, _5082 ? _5597 : _5599));
        float _5856 = _5854.y;
        float _5857 = _5854.z;
        float _5858 = _5854.w;
        float _5863 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 320u) >> 2u) * 4 + 0));
        float _5869 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 368u) >> 2u) * 4 + 0));
        uint _5872 = (_5838 + 400u) >> 2u;
        float3 _5880 = asfloat(uint3(_548, raw_at(_5839).Load<uint>((_5872 + 1u) * 4 + 0), raw_at(_5839).Load<uint>((_5872 + 2u) * 4 + 0)));
        float _5881 = _5880.y;
        float _5894 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 480u) >> 2u) * 4 + 0));
        float _5900 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 288u) >> 2u) * 4 + 0));
        float _5906 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 304u) >> 2u) * 4 + 0));
        float _5924 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 96u) >> 2u) * 4 + 0));
        float _5939;
        if (_5880.z == 0.0f)
        {
            _5939 = _5869;
        }
        else
        {
            _5939 = clamp((((_5863 > 0.0f) && (_5900 == 0.0f)) ? (1.0f - _5858) : _5858) * _5869, 0.0f, 1.0f);
        }
        precise float _5946 = _5846 * _5684;
        bool _5947 = _5846 == 0.0f;
        float _5948 = _5947 ? 0.0f : _5946;
        precise float _5949 = _5846 * _5694;
        float _5950 = _5947 ? 0.0f : _5949;
        precise float _5951 = _5846 * _5704;
        float _5952 = _5947 ? 0.0f : _5951;
        uint _5953 = _336 >> 5u;
        uint _5957 = ByteAddressMask(_5953 + 1u, 4u);
        bool _5960 = int(_35.Load<uint>(_5957 * 4 + 0)) < int(0u);
        uint _5964 = min((_5960 ? 606783u : _35.Load<uint>(_5957 * 4 + 0)), 999999u);
        uint _5968 = ((_5960 ? (_35.Load<uint>(_5957 * 4 + 0) << 4u) : 0u) + 384u) >> 2u;
        float2 _5975 = asfloat(uint2(raw_at(_5964).Load<uint>(_5968 * 4 + 0), raw_at(_5964).Load<uint>((_5968 + 1u) * 4 + 0)));
        float _5976 = _5975.x;
        float _5977 = _5975.y;
        float4 _5985 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 56u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).Sample(sampler_at(75u), float2(_5082 ? _5596 : _5598, _5082 ? _5597 : _5599));
        float _5987 = _5985.x;
        float _5988 = _5985.y;
        float _5989 = _5985.z;
        bool _5995 = (_5976 < 0.0f) || (_5976 > 0.0f);
        float _6064;
        float _6065;
        float _6066;
        if ((_5977 < 0.0f) || (_5977 > 0.0f))
        {
            precise float _6036 = _5987 * _5684;
            precise float _6040 = _5988 * _5694;
            precise float _6043 = _5989 * _5704;
            float _6048 = mad(0.07209999859333038330078125f, _5989, mad(0.2125000059604644775390625f, _5987, 0.7153999805450439453125f * _5988));
            precise float _6049 = (-0.0f) - _5987;
            precise float _6051 = (-0.0f) - _5948;
            precise float _6053 = (-0.0f) - _5988;
            precise float _6055 = (-0.0f) - _5950;
            precise float _6057 = (-0.0f) - _5989;
            precise float _6059 = (-0.0f) - _5952;
            _6064 = mad(mad(_6051, _6048, clamp((_5987 == 0.0f) ? 0.0f : _6036, 0.0f, 1.0f)), COLOR_2.z, mad(_5948, _6048, _6049));
            _6065 = mad(mad(_6055, _6048, clamp((_5988 == 0.0f) ? 0.0f : _6040, 0.0f, 1.0f)), COLOR_2.z, mad(_5950, _6048, _6053));
            _6066 = mad(mad(_6059, _6048, clamp((_5989 == 0.0f) ? 0.0f : _6043, 0.0f, 1.0f)), COLOR_2.z, mad(_5952, _6048, _6057));
        }
        else
        {
            uint _5996 = _336 >> 5u;
            uint _6000 = ByteAddressMask(_5996 + 1u, 4u);
            bool _6003 = int(_35.Load<uint>(_6000 * 4 + 0)) < int(0u);
            uint _6007 = min((_6003 ? 606783u : _35.Load<uint>(_6000 * 4 + 0)), 999999u);
            float _6028;
            float _6029;
            float _6030;
            if (asfloat(raw_at(_6007).Load<uint>((((_6003 ? (_35.Load<uint>(_6000 * 4 + 0) << 4u) : 0u) + 336u) >> 2u) * 4 + 0)) == 1.0f)
            {
                _6028 = clamp(_5948 * _5987, 0.0f, 1.0f);
                _6029 = clamp(_5952 * _5989, 0.0f, 1.0f);
                _6030 = clamp(_5950 * _5988, 0.0f, 1.0f);
            }
            else
            {
                float _6018 = mad(0.07209999859333038330078125f, _5989, mad(0.2125000059604644775390625f, _5987, 0.7153999805450439453125f * _5988));
                _6028 = _5948 * _6018;
                _6029 = _5952 * _6018;
                _6030 = _5950 * _6018;
            }
            _6064 = _6028 - _5987;
            _6065 = _6030 - _5988;
            _6066 = _6029 - _5989;
        }
        float _6067 = mad(_6064, _5939, _5987);
        float _6068 = mad(_6065, _5939, _5988);
        float _6069 = mad(_6066, _5939, _5989);
        float _6071 = _5906 * _5672;
        float _6072 = _5906 * _5673;
        float _6073 = _5906 * _5674;
        float _6092;
        float _6093;
        float _6094;
        if (_5900 == 1.0f)
        {
            _6092 = clamp(_6073 * (_5995 ? _6069 : _5989), 0.0f, 1.0f);
            _6093 = clamp(_6072 * (_5995 ? _6068 : _5988), 0.0f, 1.0f);
            _6094 = clamp(_6071 * (_5995 ? _6067 : _5987), 0.0f, 1.0f);
        }
        else
        {
            float _6079 = mad(0.07209999859333038330078125f, _5995 ? _6069 : _5989, mad(0.2125000059604644775390625f, _5995 ? _6067 : _5987, 0.7153999805450439453125f * (_5995 ? _6068 : _5988)));
            _6092 = _6073 * _6079;
            _6093 = _6072 * _6079;
            _6094 = _6071 * _6079;
        }
        float _6097 = clamp(_5749.y * _5720, 0.0f, 1.0f);
        float _6099 = _5995 ? _6067 : _5987;
        float _6101 = _5995 ? _6068 : _5988;
        float _6103 = _5995 ? _6069 : _5989;
        float _6106 = ((_5881 < 0.0f) || (_5881 > 0.0f)) ? clamp(_5858 * _5863, 0.0f, 1.0f) : _5863;
        float _6107 = mad(_6094 - _6099, _6106, _6099);
        float _6108 = mad(_6093 - _6101, _6106, _6101);
        float _6109 = mad(_6092 - _6103, _6106, _6103);
        bool _6110 = 0.0f < (_6097 + clamp(_5749.x * _5720, 0.0f, 1.0f));
        float _6114 = mad(_6067 - _6107, COLOR.w, _6107);
        float _6115 = mad(_6068 - _6108, COLOR.w, _6108);
        float _6116 = mad(_6069 - _6109, COLOR.w, _6109);
        float _6253;
        float _6254;
        float _6255;
        float _6256;
        float _6257;
        float _6258;
        float _6259;
        float _6260;
        if (_6110)
        {
            uint _6120 = _95 >> 5u;
            uint _6124 = ByteAddressMask(_6120 + 6u, 4u);
            bool _6127 = int(_35.Load<uint>(_6124 * 4 + 0)) < int(0u);
            uint _6130 = min((_6127 ? 606783u : _35.Load<uint>(_6124 * 4 + 0)), 999999u);
            uint _6132 = min(_35.Load<uint>(_6124 * 4 + 0), 2097151u);
            uint _6138 = (_6127 ? (_35.Load<uint>(_6124 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_6132, 4u) * 4 + 0)) >> 2u;
            float3 _6148 = asfloat(uint3(raw_at(_6130).Load<uint>(_6138 * 4 + 0), raw_at(_6130).Load<uint>((_6138 + 1u) * 4 + 0), raw_at(_6130).Load<uint>((_6138 + 2u) * 4 + 0)));
            float _6149 = _6148.x;
            float _6150 = _6148.y;
            float _6151 = _6148.z;
            uint _6152 = _336 >> 5u;
            uint _6154 = ByteAddressMask(_6152, 4u);
            uint2 _6160 = uint2(_35.Load<uint>(_6154 * 4 + 0), _35.Load<uint>((_6154 + 1u) * 4 + 0));
            uint _6161 = _6160.y;
            bool _6162 = int(_6161) < int(0u);
            uint _6166 = min((_6162 ? 606783u : _6161), 999999u);
            uint _6169 = ((_6162 ? (_6161 << 4u) : 0u) + 528u) >> 2u;
            float4 _6177 = asfloat(uint4(_548, _548, raw_at(_6166).Load<uint>((_6169 + 2u) * 4 + 0), raw_at(_6166).Load<uint>((_6169 + 3u) * 4 + 0)));
            float _6185 = sqrt(mad(_6151, _6151, mad(_6150, _6150, _6149 * _6149)));
            float4 _6195 = array_at(min((_5663 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((_6177.z * (_5082 ? _5596 : _5598)) * _6185, (_6177.w * (_5082 ? _5597 : _5599)) * _6185, round(asfloat(raw_at(_5732).Load<uint>(((_5731 + 512u) >> 2u) * 4 + 0)))));
            uint _6200 = _6160.x;
            bool _6201 = int(_6200) < int(0u);
            uint _6204 = _6201 ? (_6200 << 4u) : 0u;
            uint _6205 = min((_6201 ? 606783u : _6200), 999999u);
            uint _6207 = _6204 >> 2u;
            float3 _6217 = asfloat(uint3(raw_at(_6205).Load<uint>(_6207 * 4 + 0), raw_at(_6205).Load<uint>((_6207 + 1u) * 4 + 0), raw_at(_6205).Load<uint>((_6207 + 2u) * 4 + 0)));
            float _6230 = max(1.0f, _6097) * _5709;
            float _6234 = mad((-0.5f) + _6195.z, _5709, 0.5f);
            float _6236 = clamp(_6234, 0.0f, 1.0f);
            float _6246 = mad(mad(_6236, 2.0f, -1.0f), _6217.x, 1.0f);
            _6253 = clamp(mad(0.5f * clamp(mad(_6234, 2.0f, -1.0f), 0.0f, 1.0f), _6217.z, mad(_6217.y, clamp(mad(_6234, -2.0f, 1.0f), 0.0f, 1.0f), _5856)), 0.0f, 1.0f);
            _6254 = _6246 * _6116;
            _6255 = _6246 * _6115;
            _6256 = _6246 * _6114;
            _6257 = _6234;
            _6258 = mad(mad(_6236, -2.0f, 1.0f), asfloat(uint2(_548, raw_at(_6205).Load<uint>((((_6204 + 16u) >> 2u) + 1u) * 4 + 0))).y, _5894);
            _6259 = _6230 * mad(_6195.y, 2.0f, -1.0f);
            _6260 = _6230 * mad(_6195.x, 2.0f, -1.0f);
        }
        else
        {
            _6253 = _5856;
            _6254 = _6116;
            _6255 = _6115;
            _6256 = _6114;
            _6257 = 0.0f;
            _6258 = _5894;
            _6259 = 0.0f;
            _6260 = 0.0f;
        }
        precise float _6264 = (-0.0f) - _6259;
        precise float _6266 = (-0.0f) - _6260;
        float4 _6281 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 60u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).SampleGrad(sampler_at(75u), float2(_5082 ? _5596 : _5598, _5082 ? _5597 : _5599), gUnbiased * float2(_5082 ? _5622 : _5624, _5082 ? _5623 : _5625), gUnbiased * float2(_5082 ? _5626 : _5628, _5082 ? _5627 : _5629));
        float _6291 = _5924 * mad(_6281.y, 2.0f, -1.0f);
        float _6292 = _5924 * mad(_6281.x, 2.0f, -1.0f);
        precise float _6293 = (-0.0f) - _6291;
        float _6295 = mad(_6259, _6097, _6291);
        precise float _6296 = (-0.0f) - _6292;
        float _6298 = mad(_6260, _6097, _6292);
        float _6303 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_6266, _6260, mad(_6264, _6259, 1.0f)))), _6097, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_6296, _6292, mad(_6293, _6291, 1.0f))));
        float _6306 = rsqrt(max(mad(_6303, _6303, mad(_6298, _6298, _6295 * _6295)), 1.1754943508222875079687365372222e-38f));
        float _6307 = _6306 * _6295;
        float _6308 = _6306 * _6298;
        float _6313 = _6303 * _6306;
        float _6321 = mad(_6313, _5403, mad(_6308, _5082 ? _5460 : _5285, _6307 * (_5082 ? _5450 : _5465)));
        float _6324 = mad(_6313, _5410, mad(_6308, _5082 ? _5461 : _5466, _6307 * (_5082 ? _5458 : _5470)));
        precise float _6325 = (-0.0f) - _6253;
        precise float _6327 = (-0.0f) - _5807;
        float _6329 = mad(_6313, _5401, mad(_6308, _5082 ? _5459 : _5471, _6307 * (_5082 ? _5453 : _5469)));
        precise float _6330 = (-0.0f) - _5804;
        precise float _6332 = (-0.0f) - _5810;
        float _6335 = clamp(1.0f - mad(_6332, _6329, mad(_6330, _6324, _6327 * _6321)), 0.0f, 1.0f);
        float _6336 = _6335 * _6335;
        float _6337 = _6336 * _6336;
        float _6373;
        if (_6110)
        {
            float _6341 = _5857 + _5857;
            precise float _6345 = (-0.0f) - _6341;
            precise float _6349 = (-0.0f) - _5857;
            uint _6353 = _336 >> 5u;
            uint _6355 = ByteAddressMask(_6353, 4u);
            bool _6358 = int(_35.Load<uint>(_6355 * 4 + 0)) < int(0u);
            uint _6362 = min((_6358 ? 606783u : _35.Load<uint>(_6355 * 4 + 0)), 999999u);
            _6373 = mad(asfloat(uint3(_548, _548, raw_at(_6362).Load<uint>(((((_6358 ? (_35.Load<uint>(_6355 * 4 + 0) << 4u) : 0u) + 16u) >> 2u) + 2u) * 4 + 0))).z, mad(mad(mad(1.0f - _5857, -2.0f, -0.0f), 1.0f - _6257, mad(_6345, _6257, 1.0f)), (0.5f > _5857) ? 0.0f : 1.0f, mad(_6341, _6257, _6349)), _5857);
        }
        else
        {
            _6373 = _5857;
        }
        precise float _6387 = asfloat(raw_at(_5839).Load<uint>(((_5838 + 496u) >> 2u) * 4 + 0)) * _5709;
        _6388 = _6256 * _5709;
        _6389 = _6254 * _5709;
        _6390 = _6255 * _5709;
        _6391 = mad(_6337 * _6337, _6336 * mad(_6253, asfloat(raw_at(_5839).Load<uint>(((_5838 + 416u) >> 2u) * 4 + 0)) + 1.0f, _6325), _6253) * _5709;
        _6392 = _6387;
        _6393 = _5858 * _5709;
        _6394 = _6258 * _5709;
        _6395 = mad(asfloat(raw_at(_5839).Load<uint>(((_5838 + 160u) >> 2u) * 4 + 0)), (-0.4941176474094390869140625f) + _6373, 0.4941176474094390869140625f + asfloat(raw_at(_5839).Load<uint>(((_5838 + 176u) >> 2u) * 4 + 0))) * _5709;
        _6396 = _6329 * _5709;
        _6397 = _6324 * _5709;
        _6398 = _6321 * _5709;
    }
    uint _6399 = _336 >> 5u;
    uint _6403 = ByteAddressMask(_6399 + 1u, 4u);
    bool _6406 = int(_35.Load<uint>(_6403 * 4 + 0)) < int(0u);
    uint _6410 = min((_6406 ? 606783u : _35.Load<uint>(_6403 * 4 + 0)), 999999u);
    float _7010;
    float _7011;
    float _7012;
    float _7013;
    float _7014;
    float _7015;
    float _7016;
    float _7017;
    float _7018;
    float _7019;
    float _7020;
    if (!((0.0f < _5798) && _5811))
    {
        _7010 = _6388;
        _7011 = _6389;
        _7012 = _6390;
        _7013 = _6391;
        _7014 = _6392;
        _7015 = _6393;
        _7016 = _6394;
        _7017 = _6395;
        _7018 = _6396;
        _7019 = _6397;
        _7020 = _6398;
    }
    else
    {
        uint _6425 = _336 >> 5u;
        uint _6429 = ByteAddressMask(_6425 + 1u, 4u);
        bool _6432 = int(_35.Load<uint>(_6429 * 4 + 0)) < int(0u);
        uint _6435 = _6432 ? (_35.Load<uint>(_6429 * 4 + 0) << 4u) : 0u;
        uint _6436 = min((_6432 ? 606783u : _35.Load<uint>(_6429 * 4 + 0)), 999999u);
        float2 _6444 = asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 352u) >> 2u) + 1u) * 4 + 0)));
        float _6445 = _6444.y;
        float4 _6453 = tex_at(min((_5044 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5083 ? _5596 : _5598, _5083 ? _5597 : _5599));
        float _6455 = _6453.y;
        float _6456 = _6453.z;
        float _6457 = _6453.w;
        float2 _6464 = asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 320u) >> 2u) + 1u) * 4 + 0)));
        float _6465 = _6464.y;
        float2 _6472 = asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 368u) >> 2u) + 1u) * 4 + 0)));
        float _6473 = _6472.y;
        uint _6475 = (_6435 + 400u) >> 2u;
        float3 _6483 = asfloat(uint3(_548, raw_at(_6436).Load<uint>((_6475 + 1u) * 4 + 0), raw_at(_6436).Load<uint>((_6475 + 2u) * 4 + 0)));
        float _6484 = _6483.y;
        float2 _6500 = asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 480u) >> 2u) + 1u) * 4 + 0)));
        float _6501 = _6500.y;
        float2 _6508 = asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 288u) >> 2u) + 1u) * 4 + 0)));
        float _6509 = _6508.y;
        float2 _6516 = asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 304u) >> 2u) + 1u) * 4 + 0)));
        float _6517 = _6516.y;
        float2 _6540 = asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 96u) >> 2u) + 1u) * 4 + 0)));
        float _6541 = _6540.y;
        float _6558;
        if (_6483.z == 0.0f)
        {
            _6558 = _6473;
        }
        else
        {
            _6558 = clamp((((_6465 > 0.0f) && (_6509 == 0.0f)) ? (1.0f - _6457) : _6457) * _6473, 0.0f, 1.0f);
        }
        precise float _6565 = _6445 * _5684;
        bool _6566 = _6445 == 0.0f;
        float _6567 = _6566 ? 0.0f : _6565;
        precise float _6568 = _6445 * _5694;
        float _6569 = _6566 ? 0.0f : _6568;
        precise float _6570 = _6445 * _5704;
        float _6571 = _6566 ? 0.0f : _6570;
        uint _6572 = _336 >> 5u;
        uint _6576 = ByteAddressMask(_6572 + 1u, 4u);
        bool _6579 = int(_35.Load<uint>(_6576 * 4 + 0)) < int(0u);
        uint _6583 = min((_6579 ? 606783u : _35.Load<uint>(_6576 * 4 + 0)), 999999u);
        uint _6586 = ((_6579 ? (_35.Load<uint>(_6576 * 4 + 0) << 4u) : 0u) + 384u) >> 2u;
        float2 _6593 = asfloat(uint2(raw_at(_6583).Load<uint>(_6586 * 4 + 0), raw_at(_6583).Load<uint>((_6586 + 1u) * 4 + 0)));
        float _6594 = _6593.x;
        float _6595 = _6593.y;
        float4 _6603 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 48u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).Sample(sampler_at(75u), float2(_5083 ? _5596 : _5598, _5083 ? _5597 : _5599));
        float _6605 = _6603.x;
        float _6606 = _6603.y;
        float _6607 = _6603.z;
        bool _6613 = (_6594 < 0.0f) || (_6594 > 0.0f);
        float _6684;
        float _6685;
        float _6686;
        if ((_6595 < 0.0f) || (_6595 > 0.0f))
        {
            precise float _6656 = _6605 * _5684;
            precise float _6660 = _6606 * _5694;
            precise float _6663 = _6607 * _5704;
            float _6668 = mad(0.07209999859333038330078125f, _6607, mad(0.2125000059604644775390625f, _6605, 0.7153999805450439453125f * _6606));
            precise float _6669 = (-0.0f) - _6605;
            precise float _6671 = (-0.0f) - _6567;
            precise float _6673 = (-0.0f) - _6606;
            precise float _6675 = (-0.0f) - _6569;
            precise float _6677 = (-0.0f) - _6607;
            precise float _6679 = (-0.0f) - _6571;
            _6684 = mad(mad(_6671, _6668, clamp((_6605 == 0.0f) ? 0.0f : _6656, 0.0f, 1.0f)), COLOR_2.z, mad(_6567, _6668, _6669));
            _6685 = mad(mad(_6675, _6668, clamp((_6606 == 0.0f) ? 0.0f : _6660, 0.0f, 1.0f)), COLOR_2.z, mad(_6569, _6668, _6673));
            _6686 = mad(mad(_6679, _6668, clamp((_6607 == 0.0f) ? 0.0f : _6663, 0.0f, 1.0f)), COLOR_2.z, mad(_6571, _6668, _6677));
        }
        else
        {
            uint _6614 = _336 >> 5u;
            uint _6618 = ByteAddressMask(_6614 + 1u, 4u);
            bool _6621 = int(_35.Load<uint>(_6618 * 4 + 0)) < int(0u);
            uint _6625 = min((_6621 ? 606783u : _35.Load<uint>(_6618 * 4 + 0)), 999999u);
            float _6648;
            float _6649;
            float _6650;
            if (asfloat(uint2(_548, raw_at(_6625).Load<uint>(((((_6621 ? (_35.Load<uint>(_6618 * 4 + 0) << 4u) : 0u) + 336u) >> 2u) + 1u) * 4 + 0))).y == 1.0f)
            {
                _6648 = clamp(_6567 * _6605, 0.0f, 1.0f);
                _6649 = clamp(_6571 * _6607, 0.0f, 1.0f);
                _6650 = clamp(_6569 * _6606, 0.0f, 1.0f);
            }
            else
            {
                float _6638 = mad(0.07209999859333038330078125f, _6607, mad(0.2125000059604644775390625f, _6605, 0.7153999805450439453125f * _6606));
                _6648 = _6567 * _6638;
                _6649 = _6571 * _6638;
                _6650 = _6569 * _6638;
            }
            _6684 = _6648 - _6605;
            _6685 = _6650 - _6606;
            _6686 = _6649 - _6607;
        }
        float _6687 = mad(_6684, _6558, _6605);
        float _6688 = mad(_6685, _6558, _6606);
        float _6689 = mad(_6686, _6558, _6607);
        float _6691 = _6517 * _5672;
        float _6692 = _6517 * _5673;
        float _6693 = _6517 * _5674;
        float _6712;
        float _6713;
        float _6714;
        if (_6509 == 1.0f)
        {
            _6712 = clamp(_6693 * (_6613 ? _6689 : _6607), 0.0f, 1.0f);
            _6713 = clamp(_6692 * (_6613 ? _6688 : _6606), 0.0f, 1.0f);
            _6714 = clamp(_6691 * (_6613 ? _6687 : _6605), 0.0f, 1.0f);
        }
        else
        {
            float _6699 = mad(0.07209999859333038330078125f, _6613 ? _6689 : _6607, mad(0.2125000059604644775390625f, _6613 ? _6687 : _6605, 0.7153999805450439453125f * (_6613 ? _6688 : _6606)));
            _6712 = _6693 * _6699;
            _6713 = _6692 * _6699;
            _6714 = _6691 * _6699;
        }
        float _6717 = clamp(_5761.y * _5720, 0.0f, 1.0f);
        float _6719 = _6613 ? _6687 : _6605;
        float _6721 = _6613 ? _6688 : _6606;
        float _6723 = _6613 ? _6689 : _6607;
        float _6726 = ((_6484 < 0.0f) || (_6484 > 0.0f)) ? clamp(_6457 * _6465, 0.0f, 1.0f) : _6465;
        float _6727 = mad(_6714 - _6719, _6726, _6719);
        float _6728 = mad(_6713 - _6721, _6726, _6721);
        float _6729 = mad(_6712 - _6723, _6726, _6723);
        bool _6730 = 0.0f < (_6717 + clamp(_5761.x * _5720, 0.0f, 1.0f));
        float _6734 = mad(_6687 - _6727, COLOR.w, _6727);
        float _6735 = mad(_6688 - _6728, COLOR.w, _6728);
        float _6736 = mad(_6689 - _6729, COLOR.w, _6729);
        float _6875;
        float _6876;
        float _6877;
        float _6878;
        float _6879;
        float _6880;
        float _6881;
        float _6882;
        if (_6730)
        {
            uint _6740 = _95 >> 5u;
            uint _6744 = ByteAddressMask(_6740 + 6u, 4u);
            bool _6747 = int(_35.Load<uint>(_6744 * 4 + 0)) < int(0u);
            uint _6750 = min((_6747 ? 606783u : _35.Load<uint>(_6744 * 4 + 0)), 999999u);
            uint _6752 = min(_35.Load<uint>(_6744 * 4 + 0), 2097151u);
            uint _6758 = (_6747 ? (_35.Load<uint>(_6744 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_6752, 4u) * 4 + 0)) >> 2u;
            float3 _6768 = asfloat(uint3(raw_at(_6750).Load<uint>(_6758 * 4 + 0), raw_at(_6750).Load<uint>((_6758 + 1u) * 4 + 0), raw_at(_6750).Load<uint>((_6758 + 2u) * 4 + 0)));
            float _6769 = _6768.x;
            float _6770 = _6768.y;
            float _6771 = _6768.z;
            uint _6772 = _336 >> 5u;
            uint _6774 = ByteAddressMask(_6772, 4u);
            uint2 _6780 = uint2(_35.Load<uint>(_6774 * 4 + 0), _35.Load<uint>((_6774 + 1u) * 4 + 0));
            uint _6781 = _6780.y;
            bool _6782 = int(_6781) < int(0u);
            uint _6786 = min((_6782 ? 606783u : _6781), 999999u);
            uint _6789 = ((_6782 ? (_6781 << 4u) : 0u) + 544u) >> 2u;
            float4 _6797 = asfloat(uint4(_548, _548, raw_at(_6786).Load<uint>((_6789 + 2u) * 4 + 0), raw_at(_6786).Load<uint>((_6789 + 3u) * 4 + 0)));
            uint _6800 = _6780.x;
            bool _6801 = int(_6800) < int(0u);
            uint _6804 = _6801 ? (_6800 << 4u) : 0u;
            uint _6805 = min((_6801 ? 606783u : _6800), 999999u);
            float _6817 = sqrt(mad(_6771, _6771, mad(_6770, _6770, _6769 * _6769)));
            float4 _6827 = array_at(min((_5663 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((_6797.z * (_5083 ? _5596 : _5598)) * _6817, (_6797.w * (_5083 ? _5597 : _5599)) * _6817, round(asfloat(uint2(_548, raw_at(_6410).Load<uint>(((((_6406 ? (_35.Load<uint>(_6403 * 4 + 0) << 4u) : 0u) + 512u) >> 2u) + 1u) * 4 + 0))).y)));
            uint _6841 = (_6804 + 32u) >> 2u;
            float2 _6848 = asfloat(uint2(raw_at(_6805).Load<uint>(_6841 * 4 + 0), raw_at(_6805).Load<uint>((_6841 + 1u) * 4 + 0)));
            float _6854 = mad((-0.5f) + _6827.z, _5798, 0.5f);
            float _6856 = clamp(_6854, 0.0f, 1.0f);
            float _6861 = max(1.0f, _6717) * _5798;
            float _6867 = mad(mad(_6856, 2.0f, -1.0f), asfloat(uint4(_548, _548, _548, raw_at(_6805).Load<uint>((((_6804 + 16u) >> 2u) + 3u) * 4 + 0))).w, 1.0f);
            _6875 = clamp(mad(0.5f * clamp(mad(_6854, 2.0f, -1.0f), 0.0f, 1.0f), _6848.y, mad(_6848.x, clamp(mad(_6854, -2.0f, 1.0f), 0.0f, 1.0f), _6455)), 0.0f, 1.0f);
            _6876 = _6867 * _6736;
            _6877 = _6867 * _6735;
            _6878 = _6867 * _6734;
            _6879 = _6854;
            _6880 = mad(mad(_6856, -2.0f, 1.0f), asfloat(raw_at(_6805).Load<uint>(((_6804 + 48u) >> 2u) * 4 + 0)), _6501);
            _6881 = _6861 * mad(_6827.y, 2.0f, -1.0f);
            _6882 = _6861 * mad(_6827.x, 2.0f, -1.0f);
        }
        else
        {
            _6875 = _6455;
            _6876 = _6736;
            _6877 = _6735;
            _6878 = _6734;
            _6879 = 0.0f;
            _6880 = _6501;
            _6881 = 0.0f;
            _6882 = 0.0f;
        }
        precise float _6886 = (-0.0f) - _6881;
        precise float _6888 = (-0.0f) - _6882;
        float4 _6903 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 40u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).SampleGrad(sampler_at(75u), float2(_5083 ? _5596 : _5598, _5083 ? _5597 : _5599), gUnbiased * float2(_5083 ? _5622 : _5624, _5083 ? _5623 : _5625), gUnbiased * float2(_5083 ? _5626 : _5628, _5083 ? _5627 : _5629));
        float _6912 = _6541 * mad(_6903.y, 2.0f, -1.0f);
        float _6913 = _6541 * mad(_6903.x, 2.0f, -1.0f);
        precise float _6914 = (-0.0f) - _6912;
        float _6916 = mad(_6881, _6717, _6912);
        precise float _6917 = (-0.0f) - _6913;
        float _6919 = mad(_6882, _6717, _6913);
        float _6925 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_6888, _6882, mad(_6886, _6881, 1.0f)))), _6717, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_6917, _6913, mad(_6914, _6912, 1.0f))));
        float _6928 = rsqrt(max(mad(_6925, _6925, mad(_6919, _6919, _6916 * _6916)), 1.1754943508222875079687365372222e-38f));
        float _6929 = _6928 * _6916;
        float _6930 = _6928 * _6919;
        float _6933 = _6925 * _6928;
        float _6945 = mad(_6933, _5403, mad(_6930, _5083 ? _5460 : _5285, _6929 * (_5083 ? _5450 : _5465)));
        float _6946 = mad(_6933, _5410, mad(_6930, _5083 ? _5461 : _5466, _6929 * (_5083 ? _5458 : _5470)));
        float _6947 = mad(_6933, _5401, mad(_6930, _5083 ? _5459 : _5471, _6929 * (_5083 ? _5453 : _5469)));
        precise float _6948 = (-0.0f) - _6875;
        precise float _6950 = (-0.0f) - _5807;
        precise float _6952 = (-0.0f) - _5804;
        precise float _6954 = (-0.0f) - _5810;
        float _6957 = clamp(1.0f - mad(_6954, _6947, mad(_6952, _6946, _6950 * _6945)), 0.0f, 1.0f);
        float _6958 = _6957 * _6957;
        float _6959 = _6958 * _6958;
        float _6995;
        if (_6730)
        {
            float _6963 = _6456 + _6456;
            precise float _6967 = (-0.0f) - _6963;
            precise float _6969 = (-0.0f) - _6456;
            uint _6975 = _336 >> 5u;
            uint _6977 = ByteAddressMask(_6975, 4u);
            bool _6980 = int(_35.Load<uint>(_6977 * 4 + 0)) < int(0u);
            uint _6984 = min((_6980 ? 606783u : _35.Load<uint>(_6977 * 4 + 0)), 999999u);
            _6995 = mad(asfloat(uint2(_548, raw_at(_6984).Load<uint>(((((_6980 ? (_35.Load<uint>(_6977 * 4 + 0) << 4u) : 0u) + 48u) >> 2u) + 1u) * 4 + 0))).y, mad(mad(mad(1.0f - _6456, -2.0f, -0.0f), 1.0f - _6879, mad(_6967, _6879, 1.0f)), (0.5f > _6456) ? 0.0f : 1.0f, mad(_6963, _6879, _6969)), _6456);
        }
        else
        {
            _6995 = _6456;
        }
        _7010 = mad(_6878, _5798, _6388);
        _7011 = mad(_6876, _5798, _6389);
        _7012 = mad(_6877, _5798, _6390);
        _7013 = mad(mad(_6959 * _6959, _6958 * mad(_6875, asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 416u) >> 2u) + 1u) * 4 + 0))).y + 1.0f, _6948), _6875), _5798, _6391);
        _7014 = mad(asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 496u) >> 2u) + 1u) * 4 + 0))).y, _5798, _6392);
        _7015 = mad(_6457, _5798, _6393);
        _7016 = mad(_6880, _5798, _6394);
        _7017 = mad(mad(asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 160u) >> 2u) + 1u) * 4 + 0))).y, (-0.4941176474094390869140625f) + _6995, 0.4941176474094390869140625f + asfloat(uint2(_548, raw_at(_6436).Load<uint>((((_6435 + 176u) >> 2u) + 1u) * 4 + 0))).y), _5798, _6395);
        _7018 = mad(_6947, _5798, _6396);
        _7019 = mad(_6946, _5798, _6397);
        _7020 = mad(_6945, _5798, _6398);
    }
    uint _7021 = _336 >> 5u;
    uint _7025 = ByteAddressMask(_7021 + 1u, 4u);
    bool _7028 = int(_35.Load<uint>(_7025 * 4 + 0)) < int(0u);
    uint _7032 = min((_7028 ? 606783u : _35.Load<uint>(_7025 * 4 + 0)), 999999u);
    float _7628;
    float _7629;
    float _7630;
    float _7631;
    float _7632;
    float _7633;
    float _7634;
    float _7635;
    float _7636;
    float _7637;
    float _7638;
    if (!((0.0f < _5712) && _5811))
    {
        _7628 = _7010;
        _7629 = _7011;
        _7630 = _7012;
        _7631 = _7013;
        _7632 = _7014;
        _7633 = _7015;
        _7634 = _7016;
        _7635 = _7017;
        _7636 = _7018;
        _7637 = _7019;
        _7638 = _7020;
    }
    else
    {
        uint _7047 = _336 >> 5u;
        uint _7051 = ByteAddressMask(_7047 + 1u, 4u);
        bool _7054 = int(_35.Load<uint>(_7051 * 4 + 0)) < int(0u);
        uint _7057 = _7054 ? (_35.Load<uint>(_7051 * 4 + 0) << 4u) : 0u;
        uint _7058 = min((_7054 ? 606783u : _35.Load<uint>(_7051 * 4 + 0)), 999999u);
        float3 _7066 = asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 352u) >> 2u) + 2u) * 4 + 0)));
        float _7067 = _7066.z;
        float4 _7075 = tex_at(min((_5043 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_5084 ? _5596 : _5598, _5084 ? _5597 : _5599));
        float _7077 = _7075.y;
        float _7078 = _7075.z;
        float _7079 = _7075.w;
        float3 _7086 = asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 320u) >> 2u) + 2u) * 4 + 0)));
        float _7087 = _7086.z;
        float3 _7094 = asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 368u) >> 2u) + 2u) * 4 + 0)));
        float _7095 = _7094.z;
        uint _7097 = (_7057 + 400u) >> 2u;
        float3 _7105 = asfloat(uint3(_548, raw_at(_7058).Load<uint>((_7097 + 1u) * 4 + 0), raw_at(_7058).Load<uint>((_7097 + 2u) * 4 + 0)));
        float _7106 = _7105.y;
        float3 _7122 = asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 480u) >> 2u) + 2u) * 4 + 0)));
        float _7123 = _7122.z;
        float3 _7130 = asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 288u) >> 2u) + 2u) * 4 + 0)));
        float _7131 = _7130.z;
        float3 _7138 = asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 304u) >> 2u) + 2u) * 4 + 0)));
        float _7139 = _7138.z;
        float3 _7162 = asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 96u) >> 2u) + 2u) * 4 + 0)));
        float _7163 = _7162.z;
        float _7180;
        if (_7105.z == 0.0f)
        {
            _7180 = _7095;
        }
        else
        {
            _7180 = clamp((((_7087 > 0.0f) && (_7131 == 0.0f)) ? (1.0f - _7079) : _7079) * _7095, 0.0f, 1.0f);
        }
        precise float _7187 = _7067 * _5684;
        bool _7188 = _7067 == 0.0f;
        float _7189 = _7188 ? 0.0f : _7187;
        precise float _7190 = _7067 * _5694;
        float _7191 = _7188 ? 0.0f : _7190;
        precise float _7192 = _7067 * _5704;
        float _7193 = _7188 ? 0.0f : _7192;
        uint _7194 = _336 >> 5u;
        uint _7198 = ByteAddressMask(_7194 + 1u, 4u);
        bool _7201 = int(_35.Load<uint>(_7198 * 4 + 0)) < int(0u);
        uint _7205 = min((_7201 ? 606783u : _35.Load<uint>(_7198 * 4 + 0)), 999999u);
        uint _7208 = ((_7201 ? (_35.Load<uint>(_7198 * 4 + 0) << 4u) : 0u) + 384u) >> 2u;
        float2 _7215 = asfloat(uint2(raw_at(_7205).Load<uint>(_7208 * 4 + 0), raw_at(_7205).Load<uint>((_7208 + 1u) * 4 + 0)));
        float _7216 = _7215.x;
        float _7217 = _7215.y;
        float4 _7225 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 36u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).Sample(sampler_at(75u), float2(_5084 ? _5596 : _5598, _5084 ? _5597 : _5599));
        float _7227 = _7225.x;
        float _7228 = _7225.y;
        float _7229 = _7225.z;
        bool _7235 = (_7216 < 0.0f) || (_7216 > 0.0f);
        float _7306;
        float _7307;
        float _7308;
        if ((_7217 < 0.0f) || (_7217 > 0.0f))
        {
            precise float _7278 = _7227 * _5684;
            precise float _7282 = _7228 * _5694;
            precise float _7285 = _7229 * _5704;
            float _7290 = mad(0.07209999859333038330078125f, _7229, mad(0.2125000059604644775390625f, _7227, 0.7153999805450439453125f * _7228));
            precise float _7291 = (-0.0f) - _7227;
            precise float _7293 = (-0.0f) - _7189;
            precise float _7295 = (-0.0f) - _7228;
            precise float _7297 = (-0.0f) - _7191;
            precise float _7299 = (-0.0f) - _7229;
            precise float _7301 = (-0.0f) - _7193;
            _7306 = mad(mad(_7293, _7290, clamp((_7227 == 0.0f) ? 0.0f : _7278, 0.0f, 1.0f)), COLOR_2.z, mad(_7189, _7290, _7291));
            _7307 = mad(mad(_7297, _7290, clamp((_7228 == 0.0f) ? 0.0f : _7282, 0.0f, 1.0f)), COLOR_2.z, mad(_7191, _7290, _7295));
            _7308 = mad(mad(_7301, _7290, clamp((_7229 == 0.0f) ? 0.0f : _7285, 0.0f, 1.0f)), COLOR_2.z, mad(_7193, _7290, _7299));
        }
        else
        {
            uint _7236 = _336 >> 5u;
            uint _7240 = ByteAddressMask(_7236 + 1u, 4u);
            bool _7243 = int(_35.Load<uint>(_7240 * 4 + 0)) < int(0u);
            uint _7247 = min((_7243 ? 606783u : _35.Load<uint>(_7240 * 4 + 0)), 999999u);
            float _7270;
            float _7271;
            float _7272;
            if (asfloat(uint3(_548, _548, raw_at(_7247).Load<uint>(((((_7243 ? (_35.Load<uint>(_7240 * 4 + 0) << 4u) : 0u) + 336u) >> 2u) + 2u) * 4 + 0))).z == 1.0f)
            {
                _7270 = clamp(_7189 * _7227, 0.0f, 1.0f);
                _7271 = clamp(_7193 * _7229, 0.0f, 1.0f);
                _7272 = clamp(_7191 * _7228, 0.0f, 1.0f);
            }
            else
            {
                float _7260 = mad(0.07209999859333038330078125f, _7229, mad(0.2125000059604644775390625f, _7227, 0.7153999805450439453125f * _7228));
                _7270 = _7189 * _7260;
                _7271 = _7193 * _7260;
                _7272 = _7191 * _7260;
            }
            _7306 = _7270 - _7227;
            _7307 = _7272 - _7228;
            _7308 = _7271 - _7229;
        }
        float _7309 = mad(_7306, _7180, _7227);
        float _7310 = mad(_7307, _7180, _7228);
        float _7311 = mad(_7308, _7180, _7229);
        float _7313 = _7139 * _5672;
        float _7314 = _7139 * _5673;
        float _7315 = _7139 * _5674;
        float _7334;
        float _7335;
        float _7336;
        if (_7131 == 1.0f)
        {
            _7334 = clamp(_7315 * (_7235 ? _7311 : _7229), 0.0f, 1.0f);
            _7335 = clamp(_7314 * (_7235 ? _7310 : _7228), 0.0f, 1.0f);
            _7336 = clamp(_7313 * (_7235 ? _7309 : _7227), 0.0f, 1.0f);
        }
        else
        {
            float _7321 = mad(0.07209999859333038330078125f, _7235 ? _7311 : _7229, mad(0.2125000059604644775390625f, _7235 ? _7309 : _7227, 0.7153999805450439453125f * (_7235 ? _7310 : _7228)));
            _7334 = _7315 * _7321;
            _7335 = _7314 * _7321;
            _7336 = _7313 * _7321;
        }
        float _7339 = clamp(_5773.y * _5720, 0.0f, 1.0f);
        float _7341 = _7235 ? _7309 : _7227;
        float _7343 = _7235 ? _7310 : _7228;
        float _7345 = _7235 ? _7311 : _7229;
        float _7348 = ((_7106 < 0.0f) || (_7106 > 0.0f)) ? clamp(_7079 * _7087, 0.0f, 1.0f) : _7087;
        float _7349 = mad(_7336 - _7341, _7348, _7341);
        float _7350 = mad(_7335 - _7343, _7348, _7343);
        float _7351 = mad(_7334 - _7345, _7348, _7345);
        bool _7352 = 0.0f < (_7339 + clamp(_5773.x * _5720, 0.0f, 1.0f));
        float _7356 = mad(_7309 - _7349, COLOR.w, _7349);
        float _7357 = mad(_7310 - _7350, COLOR.w, _7350);
        float _7358 = mad(_7311 - _7351, COLOR.w, _7351);
        float _7496;
        float _7497;
        float _7498;
        float _7499;
        float _7500;
        float _7501;
        float _7502;
        float _7503;
        if (_7352)
        {
            uint _7362 = _95 >> 5u;
            uint _7366 = ByteAddressMask(_7362 + 6u, 4u);
            bool _7369 = int(_35.Load<uint>(_7366 * 4 + 0)) < int(0u);
            uint _7372 = min((_7369 ? 606783u : _35.Load<uint>(_7366 * 4 + 0)), 999999u);
            uint _7374 = min(_35.Load<uint>(_7366 * 4 + 0), 2097151u);
            uint _7380 = (_7369 ? (_35.Load<uint>(_7366 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_7374, 4u) * 4 + 0)) >> 2u;
            float3 _7390 = asfloat(uint3(raw_at(_7372).Load<uint>(_7380 * 4 + 0), raw_at(_7372).Load<uint>((_7380 + 1u) * 4 + 0), raw_at(_7372).Load<uint>((_7380 + 2u) * 4 + 0)));
            float _7391 = _7390.x;
            float _7392 = _7390.y;
            float _7393 = _7390.z;
            uint _7394 = _336 >> 5u;
            uint _7396 = ByteAddressMask(_7394, 4u);
            uint2 _7402 = uint2(_35.Load<uint>(_7396 * 4 + 0), _35.Load<uint>((_7396 + 1u) * 4 + 0));
            uint _7403 = _7402.y;
            bool _7404 = int(_7403) < int(0u);
            uint _7408 = min((_7404 ? 606783u : _7403), 999999u);
            uint _7411 = ((_7404 ? (_7403 << 4u) : 0u) + 560u) >> 2u;
            float4 _7419 = asfloat(uint4(_548, _548, raw_at(_7408).Load<uint>((_7411 + 2u) * 4 + 0), raw_at(_7408).Load<uint>((_7411 + 3u) * 4 + 0)));
            uint _7422 = _7402.x;
            bool _7423 = int(_7422) < int(0u);
            uint _7426 = _7423 ? (_7422 << 4u) : 0u;
            uint _7427 = min((_7423 ? 606783u : _7422), 999999u);
            uint _7430 = (_7426 + 48u) >> 2u;
            float4 _7438 = asfloat(uint4(_548, _548, raw_at(_7427).Load<uint>((_7430 + 2u) * 4 + 0), raw_at(_7427).Load<uint>((_7430 + 3u) * 4 + 0)));
            float _7446 = sqrt(mad(_7393, _7393, mad(_7392, _7392, _7391 * _7391)));
            float4 _7456 = array_at(min((_5663 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((_7419.z * (_5084 ? _5596 : _5598)) * _7446, (_7419.w * (_5084 ? _5597 : _5599)) * _7446, round(asfloat(uint3(_548, _548, raw_at(_7032).Load<uint>(((((_7028 ? (_35.Load<uint>(_7025 * 4 + 0) << 4u) : 0u) + 512u) >> 2u) + 2u) * 4 + 0))).z)));
            uint _7462 = (_7426 + 64u) >> 2u;
            float4 _7469 = asfloat(uint4(raw_at(_7427).Load<uint>(_7462 * 4 + 0), _548, _548, raw_at(_7427).Load<uint>((_7462 + 3u) * 4 + 0)));
            float _7475 = mad((-0.5f) + _7456.z, _5712, 0.5f);
            float _7477 = clamp(_7475, 0.0f, 1.0f);
            float _7482 = max(1.0f, _7339) * _5712;
            float _7488 = mad(mad(_7477, 2.0f, -1.0f), _7438.z, 1.0f);
            _7496 = clamp(mad(0.5f * clamp(mad(_7475, 2.0f, -1.0f), 0.0f, 1.0f), _7469.x, mad(_7438.w, clamp(mad(_7475, -2.0f, 1.0f), 0.0f, 1.0f), _7077)), 0.0f, 1.0f);
            _7497 = _7488 * _7358;
            _7498 = _7488 * _7357;
            _7499 = _7488 * _7356;
            _7500 = _7475;
            _7501 = mad(mad(_7477, -2.0f, 1.0f), _7469.w, _7123);
            _7502 = _7482 * mad(_7456.y, 2.0f, -1.0f);
            _7503 = _7482 * mad(_7456.x, 2.0f, -1.0f);
        }
        else
        {
            _7496 = _7077;
            _7497 = _7358;
            _7498 = _7357;
            _7499 = _7356;
            _7500 = 0.0f;
            _7501 = _7123;
            _7502 = 0.0f;
            _7503 = 0.0f;
        }
        precise float _7507 = (-0.0f) - _7502;
        precise float _7509 = (-0.0f) - _7503;
        float4 _7524 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 44u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).SampleGrad(sampler_at(75u), float2(_5084 ? _5596 : _5598, _5084 ? _5597 : _5599), gUnbiased * float2(_5084 ? _5622 : _5624, _5084 ? _5623 : _5625), gUnbiased * float2(_5084 ? _5626 : _5628, _5084 ? _5627 : _5629));
        float _7533 = _7163 * mad(_7524.y, 2.0f, -1.0f);
        float _7534 = _7163 * mad(_7524.x, 2.0f, -1.0f);
        precise float _7535 = (-0.0f) - _7533;
        float _7537 = mad(_7502, _7339, _7533);
        precise float _7538 = (-0.0f) - _7534;
        float _7540 = mad(_7503, _7339, _7534);
        float _7546 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_7509, _7503, mad(_7507, _7502, 1.0f)))), _7339, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_7538, _7534, mad(_7535, _7533, 1.0f))));
        float _7549 = rsqrt(max(mad(_7546, _7546, mad(_7540, _7540, _7537 * _7537)), 1.1754943508222875079687365372222e-38f));
        float _7550 = _7549 * _7537;
        float _7551 = _7549 * _7540;
        float _7554 = _7546 * _7549;
        float _7566 = mad(_7554, _5403, mad(_7551, _5084 ? _5460 : _5285, _7550 * (_5084 ? _5450 : _5465)));
        float _7567 = mad(_7554, _5410, mad(_7551, _5084 ? _5461 : _5466, _7550 * (_5084 ? _5458 : _5470)));
        float _7568 = mad(_7554, _5401, mad(_7551, _5084 ? _5459 : _5471, _7550 * (_5084 ? _5453 : _5469)));
        precise float _7569 = (-0.0f) - _7496;
        precise float _7571 = (-0.0f) - _5807;
        precise float _7573 = (-0.0f) - _5804;
        precise float _7575 = (-0.0f) - _5810;
        float _7578 = clamp(1.0f - mad(_7575, _7568, mad(_7573, _7567, _7571 * _7566)), 0.0f, 1.0f);
        float _7579 = _7578 * _7578;
        float _7580 = _7579 * _7579;
        float _7613;
        if (_7352)
        {
            float _7584 = _7078 + _7078;
            precise float _7588 = (-0.0f) - _7584;
            precise float _7590 = (-0.0f) - _7078;
            uint _7596 = _336 >> 5u;
            uint _7598 = ByteAddressMask(_7596, 4u);
            bool _7601 = int(_35.Load<uint>(_7598 * 4 + 0)) < int(0u);
            uint _7605 = min((_7601 ? 606783u : _35.Load<uint>(_7598 * 4 + 0)), 999999u);
            _7613 = mad(asfloat(raw_at(_7605).Load<uint>((((_7601 ? (_35.Load<uint>(_7598 * 4 + 0) << 4u) : 0u) + 80u) >> 2u) * 4 + 0)), mad(mad(mad(1.0f - _7078, -2.0f, -0.0f), 1.0f - _7500, mad(_7588, _7500, 1.0f)), (0.5f > _7078) ? 0.0f : 1.0f, mad(_7584, _7500, _7590)), _7078);
        }
        else
        {
            _7613 = _7078;
        }
        _7628 = mad(_7499, _5712, _7010);
        _7629 = mad(_7497, _5712, _7011);
        _7630 = mad(_7498, _5712, _7012);
        _7631 = mad(mad(_7580 * _7580, _7579 * mad(_7496, asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 416u) >> 2u) + 2u) * 4 + 0))).z + 1.0f, _7569), _7496), _5712, _7013);
        _7632 = mad(asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 496u) >> 2u) + 2u) * 4 + 0))).z, _5712, _7014);
        _7633 = mad(_7079, _5712, _7015);
        _7634 = mad(_7501, _5712, _7016);
        _7635 = mad(mad(asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 160u) >> 2u) + 2u) * 4 + 0))).z, (-0.4941176474094390869140625f) + _7613, 0.4941176474094390869140625f + asfloat(uint3(_548, _548, raw_at(_7058).Load<uint>((((_7057 + 176u) >> 2u) + 2u) * 4 + 0))).z), _5712, _7017);
        _7636 = mad(_7568, _5712, _7018);
        _7637 = mad(_7567, _5712, _7019);
        _7638 = mad(_7566, _5712, _7020);
    }
    uint _7639 = _336 >> 5u;
    uint _7643 = ByteAddressMask(_7639 + 1u, 4u);
    bool _7646 = int(_35.Load<uint>(_7643 * 4 + 0)) < int(0u);
    uint _7650 = min((_7646 ? 606783u : _35.Load<uint>(_7643 * 4 + 0)), 999999u);
    float _8207;
    float _8208;
    float _8209;
    float _8210;
    float _8211;
    float _8212;
    float _8213;
    float _8214;
    float _8215;
    float _8216;
    float _8217;
    if (!((0.0f < _5799) && _5811))
    {
        _8207 = _7628;
        _8208 = _7629;
        _8209 = _7630;
        _8210 = _7631;
        _8211 = _7632;
        _8212 = _7633;
        _8213 = _7634;
        _8214 = _7635;
        _8215 = _7636;
        _8216 = _7637;
        _8217 = _7638;
    }
    else
    {
        float _7663 = _5085 ? _5597 : _5599;
        float _7664 = _5085 ? _5596 : _5598;
        uint _7665 = _336 >> 5u;
        uint _7669 = ByteAddressMask(_7665 + 1u, 4u);
        bool _7672 = int(_35.Load<uint>(_7669 * 4 + 0)) < int(0u);
        uint _7675 = _7672 ? (_35.Load<uint>(_7669 * 4 + 0) << 4u) : 0u;
        uint _7676 = min((_7672 ? 606783u : _35.Load<uint>(_7669 * 4 + 0)), 999999u);
        uint _7679 = (_7675 + 400u) >> 2u;
        float3 _7687 = asfloat(uint3(_548, raw_at(_7676).Load<uint>((_7679 + 1u) * 4 + 0), raw_at(_7676).Load<uint>((_7679 + 2u) * 4 + 0)));
        float _7688 = _7687.y;
        float4 _7696 = asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 352u) >> 2u) + 3u) * 4 + 0)));
        float _7697 = _7696.w;
        float4 _7705 = tex_at(min((_5040 & 134217727u), 606782u)).Sample(sampler_at(67u), float2(_7664, _7663));
        float _7707 = _7705.y;
        float _7708 = _7705.z;
        float _7709 = _7705.w;
        float4 _7716 = asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 320u) >> 2u) + 3u) * 4 + 0)));
        float _7717 = _7716.w;
        float4 _7724 = asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 368u) >> 2u) + 3u) * 4 + 0)));
        float _7725 = _7724.w;
        uint _7727 = (_7675 + 384u) >> 2u;
        float2 _7734 = asfloat(uint2(raw_at(_7676).Load<uint>(_7727 * 4 + 0), raw_at(_7676).Load<uint>((_7727 + 1u) * 4 + 0)));
        float _7735 = _7734.x;
        float _7736 = _7734.y;
        float4 _7743 = asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 288u) >> 2u) + 3u) * 4 + 0)));
        float _7744 = _7743.w;
        float4 _7751 = asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 304u) >> 2u) + 3u) * 4 + 0)));
        float _7752 = _7751.w;
        float4 _7775 = asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 96u) >> 2u) + 3u) * 4 + 0)));
        float _7776 = _7775.w;
        float4 _7791 = asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 480u) >> 2u) + 3u) * 4 + 0)));
        float _7792 = _7791.w;
        float _7809;
        if (_7687.z == 0.0f)
        {
            _7809 = _7725;
        }
        else
        {
            _7809 = clamp((((_7717 > 0.0f) && (_7744 == 0.0f)) ? (1.0f - _7709) : _7709) * _7725, 0.0f, 1.0f);
        }
        bool _7819 = (_7735 < 0.0f) || (_7735 > 0.0f);
        precise float _7820 = _7697 * _5684;
        bool _7821 = _7697 == 0.0f;
        float _7822 = _7821 ? 0.0f : _7820;
        precise float _7823 = _7697 * _5694;
        float _7824 = _7821 ? 0.0f : _7823;
        precise float _7825 = _7697 * _5704;
        float _7826 = _7821 ? 0.0f : _7825;
        float4 _7834 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 52u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).Sample(sampler_at(75u), float2(_7664, _7663));
        float _7836 = _7834.x;
        float _7837 = _7834.y;
        float _7838 = _7834.z;
        float _7909;
        float _7910;
        float _7911;
        if ((_7736 < 0.0f) || (_7736 > 0.0f))
        {
            precise float _7881 = _7836 * _5684;
            precise float _7885 = _7837 * _5694;
            precise float _7888 = _7838 * _5704;
            float _7893 = mad(0.07209999859333038330078125f, _7838, mad(0.2125000059604644775390625f, _7836, 0.7153999805450439453125f * _7837));
            precise float _7894 = (-0.0f) - _7836;
            precise float _7896 = (-0.0f) - _7822;
            precise float _7898 = (-0.0f) - _7837;
            precise float _7900 = (-0.0f) - _7824;
            precise float _7902 = (-0.0f) - _7838;
            precise float _7904 = (-0.0f) - _7826;
            _7909 = mad(mad(_7896, _7893, clamp((_7836 == 0.0f) ? 0.0f : _7881, 0.0f, 1.0f)), COLOR_2.z, mad(_7822, _7893, _7894));
            _7910 = mad(mad(_7900, _7893, clamp((_7837 == 0.0f) ? 0.0f : _7885, 0.0f, 1.0f)), COLOR_2.z, mad(_7824, _7893, _7898));
            _7911 = mad(mad(_7904, _7893, clamp((_7838 == 0.0f) ? 0.0f : _7888, 0.0f, 1.0f)), COLOR_2.z, mad(_7826, _7893, _7902));
        }
        else
        {
            uint _7839 = _336 >> 5u;
            uint _7843 = ByteAddressMask(_7839 + 1u, 4u);
            bool _7846 = int(_35.Load<uint>(_7843 * 4 + 0)) < int(0u);
            uint _7850 = min((_7846 ? 606783u : _35.Load<uint>(_7843 * 4 + 0)), 999999u);
            float _7873;
            float _7874;
            float _7875;
            if (asfloat(uint4(_548, _548, _548, raw_at(_7850).Load<uint>(((((_7846 ? (_35.Load<uint>(_7843 * 4 + 0) << 4u) : 0u) + 336u) >> 2u) + 3u) * 4 + 0))).w == 1.0f)
            {
                _7873 = clamp(_7822 * _7836, 0.0f, 1.0f);
                _7874 = clamp(_7824 * _7837, 0.0f, 1.0f);
                _7875 = clamp(_7826 * _7838, 0.0f, 1.0f);
            }
            else
            {
                float _7863 = mad(0.07209999859333038330078125f, _7838, mad(0.2125000059604644775390625f, _7836, 0.7153999805450439453125f * _7837));
                _7873 = _7822 * _7863;
                _7874 = _7824 * _7863;
                _7875 = _7826 * _7863;
            }
            _7909 = _7873 - _7836;
            _7910 = _7874 - _7837;
            _7911 = _7875 - _7838;
        }
        float _7912 = mad(_7910, _7809, _7837);
        float _7913 = mad(_7909, _7809, _7836);
        float _7914 = mad(_7911, _7809, _7838);
        float _7916 = _7752 * _5674;
        float _7917 = _7752 * _5672;
        float _7918 = _7752 * _5673;
        float _7937;
        float _7938;
        float _7939;
        if (_7744 == 1.0f)
        {
            _7937 = clamp(_7916 * (_7819 ? _7914 : _7838), 0.0f, 1.0f);
            _7938 = clamp(_7918 * (_7819 ? _7912 : _7837), 0.0f, 1.0f);
            _7939 = clamp(_7917 * (_7819 ? _7913 : _7836), 0.0f, 1.0f);
        }
        else
        {
            float _7924 = mad(0.07209999859333038330078125f, _7819 ? _7914 : _7838, mad(0.2125000059604644775390625f, _7819 ? _7913 : _7836, 0.7153999805450439453125f * (_7819 ? _7912 : _7837)));
            _7937 = _7916 * _7924;
            _7938 = _7918 * _7924;
            _7939 = _7917 * _7924;
        }
        float _7942 = clamp(_5791.y * _5720, 0.0f, 1.0f);
        float _7944 = _7819 ? _7914 : _7838;
        float _7946 = _7819 ? _7913 : _7836;
        float _7948 = _7819 ? _7912 : _7837;
        float _7951 = ((_7688 < 0.0f) || (_7688 > 0.0f)) ? clamp(_7709 * _7717, 0.0f, 1.0f) : _7717;
        float _7952 = mad(_7937 - _7944, _7951, _7944);
        float _7953 = mad(_7939 - _7946, _7951, _7946);
        float _7954 = mad(_7938 - _7948, _7951, _7948);
        bool _7955 = 0.0f < (_7942 + clamp(_5791.x * _5720, 0.0f, 1.0f));
        float _7959 = mad(_7914 - _7952, COLOR.w, _7952);
        float _7960 = mad(_7913 - _7953, COLOR.w, _7953);
        float _7961 = mad(_7912 - _7954, COLOR.w, _7954);
        float _8074;
        float _8075;
        float _8076;
        float _8077;
        float _8078;
        float _8079;
        float _8080;
        float _8081;
        if (_7955)
        {
            float _7966 = max(1.0f, _7942) * _5799;
            uint _7967 = _95 >> 5u;
            uint _7971 = ByteAddressMask(_7967 + 6u, 4u);
            bool _7974 = int(_35.Load<uint>(_7971 * 4 + 0)) < int(0u);
            uint _7977 = min((_7974 ? 606783u : _35.Load<uint>(_7971 * 4 + 0)), 999999u);
            uint _7979 = min(_35.Load<uint>(_7971 * 4 + 0), 2097151u);
            uint _7985 = (_7974 ? (_35.Load<uint>(_7971 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_7979, 4u) * 4 + 0)) >> 2u;
            float3 _7995 = asfloat(uint3(raw_at(_7977).Load<uint>(_7985 * 4 + 0), raw_at(_7977).Load<uint>((_7985 + 1u) * 4 + 0), raw_at(_7977).Load<uint>((_7985 + 2u) * 4 + 0)));
            float _7996 = _7995.x;
            float _7997 = _7995.y;
            float _7998 = _7995.z;
            uint _7999 = _336 >> 5u;
            uint _8001 = ByteAddressMask(_7999, 4u);
            bool _8004 = int(_35.Load<uint>(_8001 * 4 + 0)) < int(0u);
            uint _8007 = _8004 ? (_35.Load<uint>(_8001 * 4 + 0) << 4u) : 0u;
            uint _8008 = min((_8004 ? 606783u : _35.Load<uint>(_8001 * 4 + 0)), 999999u);
            uint _8011 = (_8007 + 80u) >> 2u;
            float4 _8022 = asfloat(uint4(_548, raw_at(_8008).Load<uint>((_8011 + 1u) * 4 + 0), raw_at(_8008).Load<uint>((_8011 + 2u) * 4 + 0), raw_at(_8008).Load<uint>((_8011 + 3u) * 4 + 0)));
            float _8037 = sqrt(mad(_7998, _7998, mad(_7997, _7997, _7996 * _7996)));
            float4 _8047 = array_at(min((_5663 & 134217727u), 606782u)).Sample(sampler_at(75u), float3((_5791.z * _7664) * _8037, (_5791.w * _7663) * _8037, round(asfloat(uint4(_548, _548, _548, raw_at(_7650).Load<uint>(((((_7646 ? (_35.Load<uint>(_7643 * 4 + 0) << 4u) : 0u) + 512u) >> 2u) + 3u) * 4 + 0))).w)));
            float _8055 = mad((-0.5f) + _8047.z, _5799, 0.5f);
            float _8056 = clamp(_8055, 0.0f, 1.0f);
            float _8066 = mad(mad(_8056, 2.0f, -1.0f), _8022.y, 1.0f);
            _8074 = _8066 * _7959;
            _8075 = clamp(mad(0.5f * clamp(mad(_8055, 2.0f, -1.0f), 0.0f, 1.0f), _8022.w, mad(_8022.z, clamp(mad(_8055, -2.0f, 1.0f), 0.0f, 1.0f), _7707)), 0.0f, 1.0f);
            _8076 = _8066 * _7961;
            _8077 = _8066 * _7960;
            _8078 = _8055;
            _8079 = mad(mad(_8056, -2.0f, 1.0f), asfloat(uint3(_548, _548, raw_at(_8008).Load<uint>((((_8007 + 96u) >> 2u) + 2u) * 4 + 0))).z, _7792);
            _8080 = _7966 * mad(_8047.x, 2.0f, -1.0f);
            _8081 = _7966 * mad(_8047.y, 2.0f, -1.0f);
        }
        else
        {
            _8074 = _7959;
            _8075 = _7707;
            _8076 = _7961;
            _8077 = _7960;
            _8078 = 0.0f;
            _8079 = _7792;
            _8080 = 0.0f;
            _8081 = 0.0f;
        }
        precise float _8083 = (-0.0f) - _8081;
        precise float _8085 = (-0.0f) - _8080;
        float4 _8100 = tex_at(min((asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 28u), _144) + _143) >> 2u) * 4 + 0))) & 134217727u), 606782u)).SampleGrad(sampler_at(75u), float2(_7664, _7663), gUnbiased * float2(_5085 ? _5622 : _5624, _5085 ? _5623 : _5625), gUnbiased * float2(_5085 ? _5626 : _5628, _5085 ? _5627 : _5629));
        float _8110 = _7776 * mad(_8100.y, 2.0f, -1.0f);
        float _8111 = _7776 * mad(_8100.x, 2.0f, -1.0f);
        precise float _8112 = (-0.0f) - _8110;
        float _8114 = mad(_8081, _7942, _8110);
        precise float _8115 = (-0.0f) - _8111;
        float _8117 = mad(_8080, _7942, _8111);
        float _8122 = mad((-1.0f) + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_8085, _8080, mad(_8083, _8081, 1.0f)))), _7942, 1.0f) * sqrt(max(9.9999997473787516355514526367188e-05f, mad(_8115, _8111, mad(_8112, _8110, 1.0f))));
        float _8125 = rsqrt(max(mad(_8122, _8122, mad(_8117, _8117, _8114 * _8114)), 1.1754943508222875079687365372222e-38f));
        float _8126 = _8125 * _8114;
        float _8127 = _8125 * _8117;
        float _8130 = _8122 * _8125;
        float _8142 = mad(_8130, _5403, mad(_8127, _5085 ? _5460 : _5285, _8126 * (_5085 ? _5450 : _5465)));
        float _8143 = mad(_8130, _5410, mad(_8127, _5085 ? _5461 : _5466, _8126 * (_5085 ? _5458 : _5470)));
        float _8144 = mad(_8130, _5401, mad(_8127, _5085 ? _5459 : _5471, _8126 * (_5085 ? _5453 : _5469)));
        precise float _8145 = (-0.0f) - _8075;
        precise float _8147 = (-0.0f) - _5807;
        precise float _8149 = (-0.0f) - _5804;
        precise float _8151 = (-0.0f) - _5810;
        float _8154 = clamp(1.0f - mad(_8151, _8144, mad(_8149, _8143, _8147 * _8142)), 0.0f, 1.0f);
        float _8155 = _8154 * _8154;
        float _8156 = _8155 * _8155;
        float _8192;
        if (_7955)
        {
            float _8160 = _7708 + _7708;
            precise float _8164 = (-0.0f) - _8160;
            precise float _8166 = (-0.0f) - _7708;
            uint _8172 = _336 >> 5u;
            uint _8174 = ByteAddressMask(_8172, 4u);
            bool _8177 = int(_35.Load<uint>(_8174 * 4 + 0)) < int(0u);
            uint _8181 = min((_8177 ? 606783u : _35.Load<uint>(_8174 * 4 + 0)), 999999u);
            _8192 = mad(asfloat(uint4(_548, _548, _548, raw_at(_8181).Load<uint>(((((_8177 ? (_35.Load<uint>(_8174 * 4 + 0) << 4u) : 0u) + 96u) >> 2u) + 3u) * 4 + 0))).w, mad(mad(mad(1.0f - _7708, -2.0f, -0.0f), 1.0f - _8078, mad(_8164, _8078, 1.0f)), (0.5f > _7708) ? 0.0f : 1.0f, mad(_8160, _8078, _8166)), _7708);
        }
        else
        {
            _8192 = _7708;
        }
        _8207 = mad(_8077, _5799, _7628);
        _8208 = mad(_8074, _5799, _7629);
        _8209 = mad(_8076, _5799, _7630);
        _8210 = mad(mad(_8156 * _8156, _8155 * mad(_8075, asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 416u) >> 2u) + 3u) * 4 + 0))).w + 1.0f, _8145), _8075), _5799, _7631);
        _8211 = mad(asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 496u) >> 2u) + 3u) * 4 + 0))).w, _5799, _7632);
        _8212 = mad(_7709, _5799, _7633);
        _8213 = mad(_8079, _5799, _7634);
        _8214 = mad(mad(asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 160u) >> 2u) + 3u) * 4 + 0))).w, (-0.4941176474094390869140625f) + _8192, 0.4941176474094390869140625f + asfloat(uint4(_548, _548, _548, raw_at(_7676).Load<uint>((((_7675 + 176u) >> 2u) + 3u) * 4 + 0))).w), _5799, _7635);
        _8215 = mad(_8144, _5799, _7636);
        _8216 = mad(_8143, _5799, _7637);
        _8217 = mad(_8142, _5799, _7638);
    }
    uint _8218 = _336 >> 5u;
    uint _8222 = ByteAddressMask(_8218 + 1u, 4u);
    bool _8225 = int(_35.Load<uint>(_8222 * 4 + 0)) < int(0u);
    uint _8228 = _8225 ? (_35.Load<uint>(_8222 * 4 + 0) << 4u) : 0u;
    uint _8229 = min((_8225 ? 606783u : _35.Load<uint>(_8222 * 4 + 0)), 999999u);
    uint _8232 = (_8228 + 128u) >> 2u;
    float4 _8245 = asfloat(uint4(raw_at(_8229).Load<uint>(_8232 * 4 + 0), raw_at(_8229).Load<uint>((_8232 + 1u) * 4 + 0), raw_at(_8229).Load<uint>((_8232 + 2u) * 4 + 0), raw_at(_8229).Load<uint>((_8232 + 3u) * 4 + 0)));
    uint _8251 = (_8228 + 192u) >> 2u;
    float4 _8264 = asfloat(uint4(raw_at(_8229).Load<uint>(_8251 * 4 + 0), raw_at(_8229).Load<uint>((_8251 + 1u) * 4 + 0), raw_at(_8229).Load<uint>((_8251 + 2u) * 4 + 0), raw_at(_8229).Load<uint>((_8251 + 3u) * 4 + 0)));
    float _8271 = mad(_5801, _4662, _8215);
    float _8273 = mad(_5801, _4664, _8217);
    float _8274 = mad(_5801, _4657, _8209);
    float _8277 = mad(_5801, _4663, _8216);
    uint _8280 = (_8228 + 384u) >> 2u;
    float4 _8288 = asfloat(uint4(_548, _548, raw_at(_8229).Load<uint>((_8280 + 2u) * 4 + 0), raw_at(_8229).Load<uint>((_8280 + 3u) * 4 + 0)));
    uint _8297 = (_8228 + 320u) >> 2u;
    float4 _8310 = asfloat(uint4(raw_at(_8229).Load<uint>(_8297 * 4 + 0), raw_at(_8229).Load<uint>((_8297 + 1u) * 4 + 0), raw_at(_8229).Load<uint>((_8297 + 2u) * 4 + 0), raw_at(_8229).Load<uint>((_8297 + 3u) * 4 + 0)));
    float _8317 = mad(_5801, _4658, _8207);
    float _8318 = mad(_5801, _4656, _8208);
    float _8321 = _447 ? _5465 : _5450;
    float _8323 = _447 ? _5285 : _5460;
    float _8330 = _447 ? _5470 : _5458;
    float _8332 = _447 ? _5466 : _5461;
    bool _8337 = asfloat(raw_at(_8229).Load<uint>(((_8228 + 400u) >> 2u) * 4 + 0)) > 0.0f;
    float _8340 = _447 ? _5471 : _5459;
    float _8341 = mad(_8271, _8340, mad(_8277, _8332, _8273 * _8323));
    float _8342 = _447 ? _5469 : _5453;
    float _8343 = mad(_8271, _8342, mad(_8277, _8330, _8273 * _8321));
    float _8345 = mad(_8271, _5401, mad(_8277, _5410, _8273 * _5403));
    float _8348 = mad(_8245.y, _450 ? TEXCOORD.y : (_447 ? TEXCOORD.w : TEXCOORD_1.y), _8245.w);
    float _8353 = mad(_8245.x, _450 ? TEXCOORD.x : (_447 ? TEXCOORD.z : TEXCOORD_1.x), _8245.z);
    float _8363;
    float _8364;
    if (_408 <= 1.0f)
    {
        _8363 = _8348;
        _8364 = _8353;
    }
    else
    {
        _8363 = mad(0.99609375f, _8348, 0.001953125f);
        _8364 = mad(0.99609375f, _8353, 0.001953125f);
    }
    uint _8365 = asuint(asfloat(raw_at(_133).Load<uint>(((min((_101 + 32u), _144) + _143) >> 2u) * 4 + 0)));
    uint _8371;
    uint _8372;
    if (_408 <= 0.0f)
    {
        _8371 = min((_8365 & 134217727u), 606782u);
        _8372 = 67u;
    }
    else
    {
        _8371 = min((_8365 & 134217727u), 606782u);
        _8372 = 64u;
    }
    float4 _8378 = tex_at(_8371).Sample(sampler_at(_8372), float2(_8364, _8363));
    float _8382 = max(9.9999997473787516355514526367188e-05f, ((1.0f - _5801) * (1.0f - COLOR_2.y)) * mad(_8264.z, _5712, mad(_8264.w, _5799, mad(_8264.x, _5709, _8264.y * _5798))));
    uint _8383 = _107 >> 5u;
    uint _8389 = ByteAddressMask(_8383 + 55u, 4u);
    bool _8392 = int(_35.Load<uint>(_8389 * 4 + 0)) < int(0u);
    uint _8395 = min((_8392 ? 606783u : _35.Load<uint>(_8389 * 4 + 0)), 999999u);
    uint _8397 = min(_35.Load<uint>(_8389 * 4 + 0), 2097151u);
    uint _8402 = _8392 ? (_35.Load<uint>(_8389 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_8397, 4u) * 4 + 0);
    uint _8404 = (304u + _8402) >> 2u;
    float4 _8417 = asfloat(uint4(raw_at(_8395).Load<uint>(_8404 * 4 + 0), raw_at(_8395).Load<uint>((_8404 + 1u) * 4 + 0), raw_at(_8395).Load<uint>((_8404 + 2u) * 4 + 0), raw_at(_8395).Load<uint>((_8404 + 3u) * 4 + 0)));
    float _8418 = _8417.x;
    float _8419 = _8417.y;
    float _8420 = _8417.z;
    uint _8423 = (320u + _8402) >> 2u;
    float2 _8430 = asfloat(uint2(raw_at(_8395).Load<uint>(_8423 * 4 + 0), raw_at(_8395).Load<uint>((_8423 + 1u) * 4 + 0)));
    float _8431 = _8430.x;
    float _8432 = _8430.y;
    uint _8433 = _336 >> 5u;
    uint _8437 = ByteAddressMask(_8433 + 1u, 4u);
    bool _8440 = int(_35.Load<uint>(_8437 * 4 + 0)) < int(0u);
    uint _8444 = min((_8440 ? 606783u : _35.Load<uint>(_8437 * 4 + 0)), 999999u);
    uint _8447 = ((_8440 ? (_35.Load<uint>(_8437 * 4 + 0) << 4u) : 0u) + 80u) >> 2u;
    float4 _8460 = asfloat(uint4(raw_at(_8444).Load<uint>(_8447 * 4 + 0), raw_at(_8444).Load<uint>((_8447 + 1u) * 4 + 0), raw_at(_8444).Load<uint>((_8447 + 2u) * 4 + 0), raw_at(_8444).Load<uint>((_8447 + 3u) * 4 + 0)));
    float _8467 = mad(_8378.y, 2.0f, -1.0f) * _8382;
    float _8468 = mad(_8378.x, 2.0f, -1.0f) * _8382;
    precise float _8469 = (-0.0f) - _8467;
    precise float _8471 = (-0.0f) - _8468;
    precise float _8476 = (-0.0f) - _8341;
    precise float _8477 = (-0.0f) - (_8467 * _8343);
    float _8479 = 1.0f + sqrt(max(9.9999997473787516355514526367188e-05f, mad(_8471, _8468, mad(_8469, _8467, 1.0f))));
    float _8480 = mad(_8479, _8345, mad(_8468, _8476, _8477));
    precise float _8481 = 1.0f / _8479;
    float _8484 = mad(_8480 * _8467, _8481, _8343);
    float _8485 = mad(_8480 * _8468, _8481, _8341);
    float _8486 = _8480 - _8345;
    precise float _8487 = _8417.w - _8420;
    precise float _8489 = 1.0f / _8487;
    uint _8490 = asuint(_8489);
    float _8496 = rsqrt(max(mad(_8486, _8486, mad(_8485, _8485, _8484 * _8484)), 1.1754943508222875079687365372222e-38f));
    float _8497 = _8496 * _8484;
    float _8498 = _8496 * _8485;
    float _8504 = _600 - _8420;
    float _8506 = _8496 * _8486;
    bool _8510 = _8431 > 0.0f;
    float _8511 = asfloat(isinf(_8489) ? (2147483647u & _8490) : _8490);
    float _8518 = 1.0f - sqrt(abs(_8431));
    float _8520;
    if (_8510)
    {
        precise float _8519 = 1.0f / _8518;
        _8520 = _8519;
    }
    else
    {
        _8520 = _8518;
    }
    float _8534 = clamp((_8504 == 0.0f) ? 0.0f : (_8511 * _8504), 0.0f, 1.0f);
    precise float _8536 = (_8432 - _8534) * _8520;
    float _8539 = _8432 * _8534;
    precise float _8540 = 1.0f / (_8536 + _8534);
    precise float _8541 = _8539 * _8540;
    precise float _8549 = 1.0f / ((1.00000095367431640625f - _8534) - _8536);
    uint _8553 = QuadReadAcrossX(asuint(_5798));
    uint _8554 = QuadReadAcrossX(asuint(_5709));
    precise float _8555 = (-0.0f) - _5807;
    float _8558 = asfloat(_8553) + _5798;
    uint _8560 = QuadReadAcrossX(asuint(_5712));
    float _8562 = asfloat(_8554) + _5709;
    precise float _8564 = (-0.0f) - _5804;
    uint _8566 = QuadReadAcrossY(asuint(_8558));
    uint _8567 = QuadReadAcrossX(asuint(_5799));
    float _8569 = asfloat(_8560) + _5712;
    uint _8571 = QuadReadAcrossY(asuint(_8562));
    precise float _8575 = (-0.0f) - _5810;
    uint _8576 = QuadReadAcrossY(asuint(_8569));
    float _8580 = asfloat(_8567) + _5799;
    float _8582 = 0.25f * (asfloat(_8566) + _8558);
    float _8584 = 0.25f * (asfloat(_8571) + _8562);
    uint _8585 = QuadReadAcrossY(asuint(_8580));
    bool _8589 = _8582 > _8584;
    float _8592 = 0.25f * (asfloat(_8576) + _8569);
    float _8595 = 0.25f * (asfloat(_8585) + _8580);
    float _8597 = _8589 ? _8582 : _8584;
    float _8598 = max(_8592, _8597);
    float _8599 = mad(_8212, _8213, _5801 * _4655);
    uint _8645;
    if (max(_8595, _8598) > _5801)
    {
        uint _8605 = (_8592 > _8597) ? 2u : uint(_8589);
        uint _8607 = _336 >> 5u;
        uint _8611 = ByteAddressMask(_8607 + 1u, 4u);
        bool _8614 = int(_35.Load<uint>(_8611 * 4 + 0)) < int(0u);
        uint _8618 = min((_8614 ? 606783u : _35.Load<uint>(_8611 * 4 + 0)), 999999u);
        uint _8622 = ((_8614 ? (_35.Load<uint>(_8611 * 4 + 0) << 4u) : 0u) + 432u) >> 2u;
        float4 _8635 = asfloat(uint4(raw_at(_8618).Load<uint>(_8622 * 4 + 0), raw_at(_8618).Load<uint>((_8622 + 1u) * 4 + 0), raw_at(_8618).Load<uint>((_8622 + 2u) * 4 + 0), raw_at(_8618).Load<uint>((_8622 + 3u) * 4 + 0)));
        _8645 = uint((_8595 > _8598) ? _8635.w : ((2u == _8605) ? _8635.z : ((1u == _8605) ? _8635.y : _8635.x)));
    }
    else
    {
        _8645 = 0u;
    }
    uint _8646 = _107 >> 5u;
    uint _8647 = _8646 << 2u;
    uint _8655 = min(_35.Load<uint>(ByteAddressMask(_8646 + 147u, 4u) * 4 + 0), 999999u);
    uint _8658_dummy_parameter;
    uint _8659;
    spvTextureSize(tex_at(_8655), 0u, _8659);
    uint4 _8660 = uint4(spvTextureSize(tex_at(_8655), 0u, _8658_dummy_parameter), _548, _8659);
    uint _8664 = _8660.x - 1u;
    uint _8668 = 2u & 31u;
    uint _8673 = spvBitfieldUExtract(_8664, _8668, min((14u & 31u), (32u - _8668))) | ((_8660.y - 1u) << 14u);
    uint _8681 = ByteAddressMask(_8646 + 28u, 4u);
    bool _8684 = int(_35.Load<uint>(_8681 * 4 + 0)) < int(0u);
    uint _8687 = min((_8684 ? 606783u : _35.Load<uint>(_8681 * 4 + 0)), 999999u);
    uint _8689 = min(_35.Load<uint>(_8681 * 4 + 0), 2097151u);
    uint _8694 = _8684 ? (_35.Load<uint>(_8681 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_8689, 4u) * 4 + 0);
    uint _8696 = (256u + _8694) >> 2u;
    float4 _8709 = asfloat(uint4(raw_at(_8687).Load<uint>(_8696 * 4 + 0), raw_at(_8687).Load<uint>((_8696 + 1u) * 4 + 0), raw_at(_8687).Load<uint>((_8696 + 2u) * 4 + 0), raw_at(_8687).Load<uint>((_8696 + 3u) * 4 + 0)));
    uint _8715 = (268u + _8694) >> 2u;
    float4 _8726 = asfloat(uint4(_548, raw_at(_8687).Load<uint>((_8715 + 1u) * 4 + 0), raw_at(_8687).Load<uint>((_8715 + 2u) * 4 + 0), raw_at(_8687).Load<uint>((_8715 + 3u) * 4 + 0)));
    float _8727 = _8709.w;
    float _8728 = _8726.y;
    float _8729 = _8726.z;
    uint _8733 = (236u + _8694) >> 2u;
    float3 _8743 = asfloat(uint3(raw_at(_8687).Load<uint>(_8733 * 4 + 0), raw_at(_8687).Load<uint>((_8733 + 1u) * 4 + 0), raw_at(_8687).Load<uint>((_8733 + 2u) * 4 + 0)));
    precise float _8747 = _8727 * (-2.0f);
    precise float _8748 = _462 - _8743.x;
    precise float _8749 = _465 - _8743.y;
    precise float _8750 = _8728 + _8728;
    precise float _8751 = _8727 + _8727;
    precise float _8752 = _8709.y * _8748;
    precise float _8753 = (-0.0f) - _8749;
    float _8754 = mad(_8753, _8709.z, 1.0f);
    uint _8756 = (176u + _8694) >> 2u;
    float2 _8763 = asfloat(uint2(raw_at(_8687).Load<uint>(_8756 * 4 + 0), raw_at(_8687).Load<uint>((_8756 + 1u) * 4 + 0)));
    float _8764 = _8763.x;
    float _8766 = sqrt(_5714);
    float4 _8771 = tex_at(_8655).GatherRed(_47, float2(_8752, _8754));
    float _8772 = _8771.x;
    float _8773 = _8771.y;
    float _8774 = _8771.z;
    float _8775 = _8771.w;
    uint _8778 = ByteAddressMask(_8646 + 55u, 4u);
    bool _8781 = int(_35.Load<uint>(_8778 * 4 + 0)) < int(0u);
    uint _8784 = min((_8781 ? 606783u : _35.Load<uint>(_8778 * 4 + 0)), 999999u);
    uint _8786 = min(_35.Load<uint>(_8778 * 4 + 0), 2097151u);
    uint _8791 = _8781 ? (_35.Load<uint>(_8778 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_8786, 4u) * 4 + 0);
    uint _8794 = (1852u + _8791) >> 2u;
    float4 _8807 = asfloat(uint4(raw_at(_8784).Load<uint>(_8794 * 4 + 0), raw_at(_8784).Load<uint>((_8794 + 1u) * 4 + 0), raw_at(_8784).Load<uint>((_8794 + 2u) * 4 + 0), raw_at(_8784).Load<uint>((_8794 + 3u) * 4 + 0)));
    float _8811 = _8807.w;
    uint _8812 = asuint(_8811);
    uint _8815 = (1900u + _8791) >> 2u;
    float2 _8822 = asfloat(uint2(raw_at(_8784).Load<uint>(_8815 * 4 + 0), raw_at(_8784).Load<uint>((_8815 + 1u) * 4 + 0)));
    float _8824 = _8822.y;
    uint _8827 = (1956u + _8791) >> 2u;
    float3 _8837 = asfloat(uint3(raw_at(_8784).Load<uint>(_8827 * 4 + 0), raw_at(_8784).Load<uint>((_8827 + 1u) * 4 + 0), raw_at(_8784).Load<uint>((_8827 + 2u) * 4 + 0)));
    float _8840 = _8837.z;
    uint _8845 = asuint(asfloat(raw_at(_8687).Load<uint>((_8694 >> 2u) * 4 + 0)));
    uint _8847 = (160u + _8694) >> 2u;
    float4 _8860 = asfloat(uint4(raw_at(_8687).Load<uint>(_8847 * 4 + 0), raw_at(_8687).Load<uint>((_8847 + 1u) * 4 + 0), raw_at(_8687).Load<uint>((_8847 + 2u) * 4 + 0), raw_at(_8687).Load<uint>((_8847 + 3u) * 4 + 0)));
    uint _8867 = 14u & 31u;
    uint _8873 = 12u & 31u;
    uint _8876 = spvBitfieldUExtract(2415923116u | ((_8660.w - 1u) << 16u), _8873, min((4u & 31u), (32u - _8873)));
    precise float _8882 = _8763.y - _8764;
    precise float _8885 = 1.0f / _8811;
    uint _8886 = asuint(_8885);
    uint _8888 = (_8812 & 8388607u) | 8388608u;
    uint _8890 = 23u & 31u;
    precise float _8903 = asfloat(_8886 & 2147483647u) * asfloat(_8812 & 2139095040u);
    precise float _8904 = _8903 * 1.1920928955078125e-07f;
    precise float _8906 = float(int(_8888 * ((_8886 & 8388607u) | 8388608u))) * _8904;
    uint _8909 = _8886 - uint(int(round(_8906)));
    uint _8913 = (_8888 * ((_8909 & 8388607u) | 8388608u)) << 1u;
    precise float _8923 = _8824 + 1.0f;
    float _8925 = clamp(mad(_8837.x, _8766, _8837.y), 0.0f, 1.0f);
    precise float _8928 = _8860.w * _459;
    precise float _8930 = _8807.z * _8766;
    float _8931 = (_8599 * TEXCOORD_3.x) * _8925;
    float _8932 = (_8599 * TEXCOORD_3.y) * _8925;
    float _8933 = (_8599 * TEXCOORD_3.z) * _8925;
    precise float _8934 = 1.0f / _8923;
    uint _8935 = asuint(_8934);
    float _8936 = mad(_8882, clamp(_8928, 0.0f, 1.0f), _8764);
    precise float _8937 = _8931 * _5718;
    precise float _8940 = _8932 * _5718;
    precise float _8943 = _8933 * _5718;
    float _8946 = frac(mad(float(int(((((_8664 & 3u) | (_8673 << 2u)) & 65535u) + 1u) >> _8876)), _8752, -0.5f));
    float _8948 = (_8946 >= 1.0f) ? 0.999999940395355224609375f : _8946;
    precise float _8949 = _8824 + _5472;
    precise float _8950 = (-0.0f) - ((_8931 == 0.0f) ? 0.0f : _8937);
    float _8951 = mad(_8950, _8840, mad(_8506, _5410, mad(_8498, _8332, _8497 * _8330)));
    precise float _8952 = (-0.0f) - ((_8932 == 0.0f) ? 0.0f : _8940);
    float _8953 = mad(_8952, _8840, mad(_8506, _5403, mad(_8498, _8323, _8497 * _8321)));
    float _8954 = frac(mad(float(int((spvBitfieldUExtract(_8673, _8867, min((16u & 31u), (32u - _8867))) + 1u) >> _8876)), _8754, -0.5f));
    float _8956 = (_8954 >= 1.0f) ? 0.999999940395355224609375f : _8954;
    precise float _8957 = (-0.0f) - ((_8933 == 0.0f) ? 0.0f : _8943);
    float _8958 = mad(_8957, _8840, mad(_8506, _5401, mad(_8498, _8340, _8497 * _8342)));
    precise float _8959 = _8930 * asfloat(((spvBitfieldUExtract(_8812, _8890, min((8u & 31u), (32u - _8890))) - 1u) <= 250u) ? ((_8909 - uint(int(_8913) > int(_8888))) + uint(int(_8913) < int(-_8888))) : _8886);
    precise float _8969 = 1.0f + floor((_8930 == 0.0f) ? 0.0f : _8959);
    float _8972 = rsqrt(max(mad(_8958, _8958, mad(_8951, _8951, _8953 * _8953)), 1.1754943508222875079687365372222e-38f));
    float _8973 = _8951 * _8972;
    float _8974 = _8958 * _8972;
    precise float _8975 = _8773 - _8774;
    precise float _8976 = _8772 - _8775;
    precise float _8977 = _8774 - _8775;
    precise float _8978 = _8729 * _8772;
    precise float _8979 = _8975 - _8976;
    precise float _8980 = _8729 * _8977;
    precise float _8981 = (-0.0f) - _8729;
    precise float _8982 = (-0.0f) - _8978;
    precise float _8984 = _8729 * _8976;
    float _8985 = mad(_8977, _8948, _8775);
    precise float _8986 = _8729 * _8979;
    precise float _8989 = _8773 - _8772;
    precise float _8991 = _8750 * _8751;
    precise float _8994 = _8860.z * _8936;
    precise float _8995 = _8747 * mad(_8986, _8948, _8984);
    precise float _8997 = asfloat(isinf(_8934) ? (2147483647u & _8935) : _8935) * _8949;
    precise float _9000 = _8750 * mad(mad(_8729, _8773, mad(_8981, _8977, _8982)), _8956, _8980);
    precise float _9001 = mad(_8989, _8948, _8772) - _8985;
    precise float _9002 = _8860.x * _8936;
    precise float _9003 = _8995 * _8995;
    precise float _9004 = _8860.y * _8936;
    precise float _9006 = _8811 * _8969;
    float _9008 = _8953 * _8972;
    float _9009 = mad(_8709.x, mad(_9001, _8956, _8985), _8743.z);
    float _9012 = rsqrt(max(mad(_8991, _8991, mad(_9000, _9000, _9003)), 1.1754943508222875079687365372222e-38f));
    precise float _9013 = _9000 * _9012;
    precise float _9014 = _8995 * _9012;
    precise float _9015 = (-0.0f) - _8991;
    precise float _9016 = _9012 * _9015;
    float _9293;
    float _9294;
    float _9295;
    if (_8845 == 0u)
    {
        _9293 = 0.0f;
        _9294 = 0.0f;
        _9295 = 0.0f;
    }
    else
    {
        precise float _9017 = _459 - _9009;
        precise float _9018 = _9009 - _459;
        float _9024;
        float _9026;
        float _9028;
        float _9268;
        float _9269;
        float _9270;
        uint _9019 = 0u;
        uint _9021 = 0u;
        float _9023 = 0.0f;
        float _9025 = 0.0f;
        float _9027 = 0.0f;
        float _9067;
        uint _9070;
        bool _9189;
        float _9203;
        float _9204;
        float _9205;
        float _9219;
        float _9220;
        float _9221;
        float _9228;
        float _9238;
        float _9239;
        float _9240;
        for (;;)
        {
            uint _9029 = _9021 * 144u;
            uint _9031 = _107 >> 5u;
            uint _9036 = ByteAddressMask(_9031 + 83u, 4u);
            bool _9039 = int(_35.Load<uint>(_9036 * 4 + 0)) < int(0u);
            uint _9042 = min((_9039 ? 606783u : _35.Load<uint>(_9036 * 4 + 0)), 999999u);
            uint _9044 = min(_35.Load<uint>(_9036 * 4 + 0), 2097151u);
            uint _9049 = _9039 ? (_35.Load<uint>(_9036 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9044, 4u) * 4 + 0);
            uint _9050 = 2147483584u - _9049;
            uint _9053 = (min((_9029 + 128u), _9050) + _9049) >> 2u;
            float4 _9066 = asfloat(uint4(raw_at(_9042).Load<uint>(_9053 * 4 + 0), raw_at(_9042).Load<uint>((_9053 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9053 + 2u) * 4 + 0), raw_at(_9042).Load<uint>((_9053 + 3u) * 4 + 0)));
            _9067 = _9066.x;
            _9070 = asuint(_9066.z);
            uint _9075 = (min(_9029, _9050) + _9049) >> 2u;
            float3 _9085 = asfloat(uint3(raw_at(_9042).Load<uint>(_9075 * 4 + 0), raw_at(_9042).Load<uint>((_9075 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9075 + 2u) * 4 + 0)));
            uint _9092 = (min((_9029 + 24u), _9050) + _9049) >> 2u;
            float2 _9099 = asfloat(uint2(raw_at(_9042).Load<uint>(_9092 * 4 + 0), raw_at(_9042).Load<uint>((_9092 + 1u) * 4 + 0)));
            precise float _9102 = _465 - _9085.y;
            precise float _9103 = _459 - _9085.z;
            precise float _9104 = _462 - _9085.x;
            precise float _9106 = (-0.0f) - _9102;
            uint _9110 = (min((_9029 + 64u), _9050) + _9049) >> 2u;
            float3 _9120 = asfloat(uint3(raw_at(_9042).Load<uint>(_9110 * 4 + 0), raw_at(_9042).Load<uint>((_9110 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9110 + 2u) * 4 + 0)));
            precise float _9124 = _9066.y * _9103;
            precise float _9125 = _9099.x * _9104;
            float4 _9133 = tex_at(min((asuint(_9066.w) & 134217727u), 606782u)).SampleLevel(sampler_at(64u), float2(_9125, mad(_9106, _9099.y, 1.0f)), _9124);
            uint _9140 = (min((_9029 + 80u), _9050) + _9049) >> 2u;
            float3 _9150 = asfloat(uint3(raw_at(_9042).Load<uint>(_9140 * 4 + 0), raw_at(_9042).Load<uint>((_9140 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9140 + 2u) * 4 + 0)));
            uint _9157 = (min((_9029 + 112u), _9050) + _9049) >> 2u;
            float3 _9167 = asfloat(uint3(raw_at(_9042).Load<uint>(_9157 * 4 + 0), raw_at(_9042).Load<uint>((_9157 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9157 + 2u) * 4 + 0)));
            uint _9173 = (min((_9029 + 96u), _9050) + _9049) >> 2u;
            float3 _9183 = asfloat(uint3(raw_at(_9042).Load<uint>(_9173 * 4 + 0), raw_at(_9042).Load<uint>((_9173 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9173 + 2u) * 4 + 0)));
            _9189 = _9070 != 1u;
            uint _9192 = (min((_9029 + 52u), _9050) + _9049) >> 2u;
            float3 _9202 = asfloat(uint3(raw_at(_9042).Load<uint>(_9192 * 4 + 0), raw_at(_9042).Load<uint>((_9192 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9192 + 2u) * 4 + 0)));
            _9203 = _9202.x;
            _9204 = _9202.y;
            _9205 = _9202.z;
            uint _9208 = (min((_9029 + 36u), _9050) + _9049) >> 2u;
            float3 _9218 = asfloat(uint3(raw_at(_9042).Load<uint>(_9208 * 4 + 0), raw_at(_9042).Load<uint>((_9208 + 1u) * 4 + 0), raw_at(_9042).Load<uint>((_9208 + 2u) * 4 + 0)));
            _9219 = _9218.x;
            _9220 = _9218.y;
            _9221 = _9218.z;
            _9228 = asfloat(raw_at(_9042).Load<uint>(((min((_9029 + 48u), _9050) + _9049) >> 2u) * 4 + 0));
            precise float _9229 = _9133.x - _9120.x;
            precise float _9230 = _9133.z - _9120.z;
            precise float _9231 = _9133.y - _9120.y;
            precise float _9232 = _9229 * _9150.x;
            precise float _9234 = _9231 * _9150.y;
            precise float _9236 = _9230 * _9150.z;
            _9238 = mad(clamp(_9234, 0.0f, 1.0f), _9167.y, _9183.y);
            _9239 = mad(clamp(_9236, 0.0f, 1.0f), _9167.z, _9183.z);
            _9240 = mad(clamp(_9232, 0.0f, 1.0f), _9167.x, _9183.x);
            if (_9189)
            {
                float _11528;
                float _11529;
                float _11530;
                if (_9070 != 2u)
                {
                    _11528 = _9238;
                    _11529 = _9240;
                    _11530 = _9239;
                }
                else
                {
                    precise float _9253 = _9238 * _9238;
                    float _9255 = mad(_9239, _9239, mad(_9240, _9240, _9253));
                    float _9258 = (9.9999997473787516355514526367188e-05f < _9255) ? rsqrt(_9255) : 0.0f;
                    precise float _9259 = _9258 * _9240;
                    precise float _9262 = _9258 * _9238;
                    precise float _9265 = _9258 * _9239;
                    _11528 = (_9238 == 0.0f) ? 0.0f : _9262;
                    _11529 = (_9240 == 0.0f) ? 0.0f : _9259;
                    _11530 = (_9239 == 0.0f) ? 0.0f : _9265;
                }
                _9268 = _11528;
                _9269 = _11529;
                _9270 = _11530;
            }
            else
            {
                precise float _9241 = _9238 * _9238;
                float _9242 = mad(_9240, _9240, _9241);
                float _9245 = (9.9999997473787516355514526367188e-05f < _9242) ? rsqrt(_9242) : 0.0f;
                precise float _9246 = _9245 * _9240;
                precise float _9249 = _9245 * _9238;
                _9268 = (_9238 == 0.0f) ? 0.0f : _9249;
                _9269 = (_9240 == 0.0f) ? 0.0f : _9246;
                _9270 = _9239;
            }
            precise float _9271 = _9017 - _9204;
            precise float _9272 = _9228 + _9018;
            precise float _9273 = _9221 * _9270;
            uint _9022 = _9021 + 1u;
            precise float _9274 = _9271 * _9205;
            float _9275 = clamp(_9274, 0.0f, 1.0f);
            precise float _9276 = _9272 * _9203;
            float _9277 = clamp(_9276, 0.0f, 1.0f);
            precise float _9280 = _9219 * _9277;
            precise float _9282 = _9220 * _9275;
            precise float _9284 = 1.0f - max(_9275, _9277);
            precise float _9286 = _9067 * float(1.0f > _9275);
            precise float _9287 = _9273 * _9284;
            float _9288 = (0.0f < _9275) ? _9282 : _9280;
            precise float _9289 = _9288 * _9269;
            precise float _9290 = _9288 * _9268;
            _9024 = mad(_9287, _9286, _9023);
            _9028 = mad(_9289, _9286, _9027);
            _9026 = mad(_9290, _9286, _9025);
            uint _9020 = _9019 + 1u;
            if ((_9022 == _8845) || (_9020 >= 128u))
            {
                break;
            }
            else
            {
                _9019 = _9020;
                _9021 = _9022;
                _9023 = _9024;
                _9025 = _9026;
                _9027 = _9028;
                continue;
            }
        }
        _9293 = _9024;
        _9294 = _9026;
        _9295 = _9028;
    }
    float _9297 = clamp(mad(_8766, _8807.x, _8807.y), 0.0f, 1.0f);
    float _9298 = clamp((_8949 == 0.0f) ? 0.0f : _8997, 0.0f, 1.0f);
    precise float _9302 = _9294 + _9004;
    precise float _9303 = _9295 + _9002;
    precise float _9304 = _9293 + _8994;
    precise float _9305 = _9014 * _9302;
    precise float _9308 = (-0.0f) - mad(_9016, _9304, mad(_9013, _9303, _9305));
    float _9309 = mad(_9014, _9308, _9302);
    float _9310 = mad(_9013, _9308, _9303);
    float _9311 = mad(_9016, _9308, _9304);
    precise float _9312 = _9309 * _9309;
    float _9314 = mad(_9311, _9311, mad(_9310, _9310, _9312));
    bool _9315 = 0.001000000047497451305389404296875f < _9314;
    precise float _9317 = _9303 * _9303;
    float _9319 = rsqrt(max(_9314, 1.1754943508222875079687365372222e-38f));
    precise float _9322 = _9319 * _9310;
    precise float _9323 = _9319 * _9309;
    float _9324 = sqrt(mad(_9304, _9304, mad(_9302, _9302, _9317)));
    precise float _9325 = _9322 * _9324;
    precise float _9327 = _9323 * _9324;
    precise float _9329 = 4.0f * _9298;
    precise float _9331 = _9009 - _459;
    precise float _9332 = (_9315 ? _9325 : 0.0f) - _9303;
    precise float _9333 = (_9315 ? _9327 : 0.0f) - _9302;
    precise float _9334 = 0.25f * _8726.w;
    precise float _9336 = 1.0f / _9006;
    precise float _9339 = 0.25f * floor(_9329);
    uint _9342 = _107 >> 5u;
    uint _9343 = _9342 << 2u;
    uint _9346 = ByteAddressMask(_9342 + 28u, 4u);
    bool _9349 = int(_35.Load<uint>(_9346 * 4 + 0)) < int(0u);
    uint _9352 = min((_9349 ? 606783u : _35.Load<uint>(_9346 * 4 + 0)), 999999u);
    uint _9354 = min(_35.Load<uint>(_9346 * 4 + 0), 2097151u);
    uint _9361 = (224u + (_9349 ? (_35.Load<uint>(_9346 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9354, 4u) * 4 + 0))) >> 2u;
    float3 _9371 = asfloat(uint3(raw_at(_9352).Load<uint>(_9361 * 4 + 0), raw_at(_9352).Load<uint>((_9361 + 1u) * 4 + 0), raw_at(_9352).Load<uint>((_9361 + 2u) * 4 + 0)));
    uint _9377 = ByteAddressMask(_9342 + 55u, 4u);
    bool _9380 = int(_35.Load<uint>(_9377 * 4 + 0)) < int(0u);
    uint _9383 = min((_9380 ? 606783u : _35.Load<uint>(_9377 * 4 + 0)), 999999u);
    uint _9385 = min(_35.Load<uint>(_9377 * 4 + 0), 2097151u);
    uint _9390 = _9380 ? (_35.Load<uint>(_9377 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9385, 4u) * 4 + 0);
    uint _9393 = (1868u + _9390) >> 2u;
    float4 _9406 = asfloat(uint4(raw_at(_9383).Load<uint>(_9393 * 4 + 0), raw_at(_9383).Load<uint>((_9393 + 1u) * 4 + 0), raw_at(_9383).Load<uint>((_9393 + 2u) * 4 + 0), raw_at(_9383).Load<uint>((_9393 + 3u) * 4 + 0)));
    float _9407 = _9406.x;
    float _9410 = _9406.w;
    uint _9413 = (1884u + _9390) >> 2u;
    float4 _9426 = asfloat(uint4(raw_at(_9383).Load<uint>(_9413 * 4 + 0), raw_at(_9383).Load<uint>((_9413 + 1u) * 4 + 0), raw_at(_9383).Load<uint>((_9413 + 2u) * 4 + 0), raw_at(_9383).Load<uint>((_9413 + 3u) * 4 + 0)));
    float _9429 = _9426.z;
    precise float _9431 = _9334 * max(0.100000001490116119384765625f, _9339);
    precise float _9432 = _9371.x + _9331;
    precise float _9433 = _9432 * _9371.y;
    precise float _9435 = _9371.z * clamp(_9433, 0.0f, 1.0f);
    float _9438 = mad(_9431, mad(_9435, _9333, _9302), _465);
    float _9439 = mad(_9431, mad(_9435, _9332, _9303), _462);
    precise float _9440 = _9406.y - _9407;
    precise float _9441 = _9439 * _9336;
    precise float _9444 = _9438 * _9336;
    float _9447 = mad(_9440, clamp(_9329, 0.0f, 1.0f), _9407);
    float4 _9459 = tex_at(min(_35.Load<uint>(ByteAddressMask(_9342 + 137u, 4u) * 4 + 0), 999999u)).SampleLevel(sampler_at(66u), float2((_9439 == 0.0f) ? 0.0f : _9441, (_9438 == 0.0f) ? 0.0f : _9444), 0.0f);
    float _9463 = _9459.z;
    float _9464 = ((-0.0f) >= _5810) ? 1.0f : (-1.0f);
    float _9466 = _8564 * _9464;
    precise float _9467 = _9406.z + _9447;
    precise float _9468 = 1.0f / (_9464 - _5810);
    precise float _9470 = _8555 * _9468;
    float _9471 = (_8555 == 0.0f) ? 0.0f : _9470;
    float _9473 = _8564 * _9471;
    precise float _9475 = (-0.0f) - _9464;
    precise float _9479 = _9467 * _9463;
    precise float _9481 = _9447 * _9463;
    float _9482 = clamp(_9481, 0.0f, 1.0f);
    float _9483 = _9429 * mad(_9459.x, 2.0f, -1.0f);
    float _9484 = _9429 * mad(_9459.y, 2.0f, -1.0f);
    float _9487 = mad(mad(_9471, _8555, _9475), _9484, mad(_9473 * _9464, _9483, _8555));
    precise float _9488 = clamp(_9479, 0.0f, 1.0f) - _9482;
    float _9490 = mad(_9484, _9473, mad(_9483, mad(_8564 * _9466, _9468, -1.0f), _8564));
    precise float _9492 = 1.0f / _9488;
    uint _9493 = asuint(_9492);
    float _9494 = mad(_8555, _9484, mad(_9483, _9466, _8575));
    float _9499 = rsqrt(mad(_9494, _9494, mad(_9490, _9490, _9487 * _9487)));
    float _9500 = _8599 - _9482;
    float _9506 = clamp((_9500 == 0.0f) ? 0.0f : (asfloat(isinf(_9492) ? (2147483647u & _9493) : _9493) * _9500), 0.0f, 1.0f);
    precise float _9507 = (-0.0f) - _9008;
    precise float _9509 = (-0.0f) - _8973;
    precise float _9511 = (-0.0f) - _8974;
    precise float _9513 = 1.0f / _9426.y;
    uint _9514 = asuint(_9513);
    float _9515 = mad(mad(_9487, _9499, _9507), _9506, _9008);
    float _9516 = mad(mad(_9490, _9499, _9509), _9506, _8973);
    float _9517 = mad(mad(_9494, _9499, _9511), _9506, _8974);
    float _9528 = rsqrt(mad(_9517, _9517, mad(_9516, _9516, _9515 * _9515)));
    float _9529 = clamp((_9298 == 0.0f) ? 0.0f : (asfloat(isinf(_9513) ? (2147483647u & _9514) : _9514) * _9298), 0.0f, 1.0f) * _9297;
    float _9533 = mad(_9529, mad(_9515, _9528, _9507), _9008);
    float _9535 = mad(_9529, mad(_9516, _9528, _9509), _8973);
    float _9537 = mad(_9529, mad(_9517, _9528, _9511), _8974);
    float _9547 = rsqrt(max(mad(_9537, _9537, mad(_9535, _9535, _9533 * _9533)), 1.1754943508222875079687365372222e-38f));
    float _9548 = _8766 - _8420;
    float _9552 = _9535 * _9547;
    float _9553 = _9533 * _9547;
    float _9554 = _9537 * _9547;
    float _9556;
    if (_8510)
    {
        precise float _9555 = 1.0f / _8518;
        _9556 = _9555;
    }
    else
    {
        _9556 = _8518;
    }
    float _9559 = _8419 - _8418;
    float _9562 = (-0.4941176474094390869140625f) + mad(_5801, _4661, _8214);
    precise float _9567 = 1.0f - COLOR_2.x;
    precise float _9568 = 1.0f / max(0.17363999783992767333984375f, mad(_8575, _5401, mad(_8564, _5410, _8555 * _5403)));
    float _9571 = (mad(_9559, clamp((_8432 > _8534) ? ((_8539 == 0.0f) ? 0.0f : _8541) : mad((1.0f - _8432) * ((-1.0f) + _8534), _8549, 1.0f), 0.0f, 1.0f), _8418) * _9562) * _9568;
    precise float _9572 = _8211 * _9567;
    float _9573 = clamp((_9548 == 0.0f) ? 0.0f : (_8511 * _9548), 0.0f, 1.0f);
    precise float _9576 = (_8432 - _9573) * _9556;
    float _9579 = _8432 * _9573;
    precise float _9580 = 1.0f / (_9576 + _9573);
    precise float _9581 = _9579 * _9580;
    precise float _9587 = 1.0f / ((1.00000095367431640625f - _9573) - _9576);
    uint _9605 = _107 >> 5u;
    uint _9609 = ByteAddressMask(_9605 + 55u, 4u);
    bool _9612 = int(_35.Load<uint>(_9609 * 4 + 0)) < int(0u);
    uint _9615 = min((_9612 ? 606783u : _35.Load<uint>(_9609 * 4 + 0)), 999999u);
    uint _9617 = min(_35.Load<uint>(_9609 * 4 + 0), 2097151u);
    uint _9625 = (1912u + (_9612 ? (_35.Load<uint>(_9609 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9617, 4u) * 4 + 0))) >> 2u;
    float3 _9635 = asfloat(uint3(raw_at(_9615).Load<uint>(_9625 * 4 + 0), raw_at(_9615).Load<uint>((_9625 + 1u) * 4 + 0), raw_at(_9615).Load<uint>((_9625 + 2u) * 4 + 0)));
    precise float _9639 = 1.0f / max(0.17363999783992767333984375f, mad(_8575, _9554, mad(_8564, _9552, _8555 * _9553)));
    precise float _9640 = (-0.0f) - _9571;
    float _9642 = mad(mad(mad(_9559, clamp((_8432 > _9573) ? ((_9579 == 0.0f) ? 0.0f : _9581) : mad((1.0f - _8432) * ((-1.0f) + _9573), _9587, 1.0f), 0.0f, 1.0f), _8418) * (_9562 + (mad(_9426.x - _9410, clamp(1.33333337306976318359375f * ((-0.25f) + _9298), 0.0f, 1.0f), _9410) * _9506)), _9639, _9640), _9297, _9571);
    float _9646 = (mad(_9463, 2.0f, -1.0f) * _9297) * _9506;
    float _9649 = clamp(mad(_9426.w, _9646, _8599), 0.0f, 1.0f);
    uint _9650 = asuint(_9649);
    float _9652 = _9635.z * ((clamp(mad(_9635.x, _8766, _9635.y), 0.0f, 1.0f) * clamp(_9572 + _9572, 0.0f, 1.0f)) * clamp(mad(-10.0f, _9298, 1.0f), 0.0f, 1.0f));
    float _9930;
    uint _9931;
    float _9932;
    float _9933;
    float _9934;
    if (!((0.0f < _9652) && (0.0f < _9649)))
    {
        _9930 = _9642;
        _9931 = _9650;
        _9932 = _9554;
        _9933 = _9553;
        _9934 = _9552;
    }
    else
    {
        uint _9668 = (12616645u * (asuint(TEXCOORD_3.y) & 16777215u)) + 1013904223u;
        uint _9671 = (12616645u * (asuint(TEXCOORD_3.z) & 16777215u)) + 1013904223u;
        uint _9672 = _107 >> 5u;
        uint _9676 = ByteAddressMask(_9672 + 55u, 4u);
        bool _9679 = int(_35.Load<uint>(_9676 * 4 + 0)) < int(0u);
        uint _9682 = min((_9679 ? 606783u : _35.Load<uint>(_9676 * 4 + 0)), 999999u);
        uint _9684 = min(_35.Load<uint>(_9676 * 4 + 0), 2097151u);
        uint _9689 = _9679 ? (_35.Load<uint>(_9676 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9684, 4u) * 4 + 0);
        uint _9705 = 1013904223u + ((asuint(asfloat(raw_at(_9682).Load<uint>(((1520u + _9689) >> 2u) * 4 + 0))) & 16777215u) * 12616645u);
        uint _9709 = ((_9668 & 16777215u) * (_9705 & 16777215u)) + ((12616645u * (asuint(TEXCOORD_3.x) & 16777215u)) + 1013904223u);
        uint _9710 = _9709 & 16777215u;
        uint _9713 = (_9710 * (_9671 & 16777215u)) + _9668;
        uint _9715 = _9713 & 16777215u;
        uint _9722 = (_9715 * (((_9710 * _9715) + _9671) & 16777215u)) + _9705;
        precise float _9734 = 5.9604644775390625e-08f * float(16777215u & (((((_9713 >> 12u) ^ _9713) & 16777215u) * (((_9722 >> 12u) ^ _9722) & 16777215u)) + ((_9709 >> 12u) ^ _9709)));
        float _9736 = asfloat(raw_at(_9682).Load<uint>(((1924u + _9689) >> 2u) * 4 + 0)) * _9572;
        uint _9737 = uint(int(mad(6.0f, _9572, 2.0f)));
        float _9803;
        float _9804;
        float _9805;
        float _9806;
        if (int(0u) < int(_9737))
        {
            precise float _9741 = 1.0f / float(int(_9737));
            precise float _9742 = 1.0f / max(0.001000000047497451305389404296875f, _8575);
            float _9801;
            int _11509;
            float _11515;
            uint _9743 = 0u;
            uint _9745 = _9737;
            uint _9746;
            float _9751;
            float _9756;
            float _9757;
            float _9798;
            bool _9799;
            for (;;)
            {
                _9746 = 4294967295u + _9745;
                precise float _9748 = float(int(_9746)) + _9734;
                precise float _9749 = _9748 * _9741;
                _9751 = (_9748 == 0.0f) ? 0.0f : _9749;
                precise float _9753 = _9751 * _9751;
                float _9754 = (_9751 * _9736) * _9742;
                precise float _9755 = _9753 * _9753;
                _9756 = mad(_9754, _8564, TEXCOORD_3.x);
                _9757 = mad(_9754, _8555, TEXCOORD_3.y);
                float _9758 = 0.039999999105930328369140625f * _9755;
                float _9759 = _9756 - _333;
                float _9760 = _9757 - _334;
                uint _9763 = _107 >> 5u;
                uint _9770 = min(_35.Load<uint>(ByteAddressMask(_9763 + 137u, 4u) * 4 + 0), 999999u);
                float4 _9774 = tex_at(_9770).SampleLevel(sampler_at(66u), float2(0.5f * _9759, 0.5f * _9760), 0.0f);
                precise float _9788 = 1.0f / mad(_9755, -0.5f, 1.0f);
                uint _9789 = asuint(_9788);
                float _9793 = mad(-0.5f, _9755, tex_at(_9770).SampleLevel(sampler_at(66u), float2(mad(_9758, (-0.5f) + _9774.x, _9759) * 2.0f, mad(_9758, (-0.5f) + _9774.y, _9760) * 2.0f), 0.0f).z);
                _9798 = clamp((_9793 == 0.0f) ? 0.0f : (asfloat(isinf(_9788) ? (2147483647u & _9789) : _9789) * _9793), 0.0f, 1.0f);
                _9799 = 0.5f < _9798;
                if (_9799)
                {
                    _11509 = 0;
                    _11515 = _11524;
                    break;
                }
                bool _9800 = int(2u) > int(_9745);
                _9801 = _9800 ? (-1.0f) : _9751;
                if (_9800)
                {
                    _11509 = 1;
                    _11515 = _9801;
                    break;
                }
                else
                {
                    uint _9744 = _9743 + 1u;
                    if (_9744 < 128u)
                    {
                        _9743 = _9744;
                        _9745 = _9746;
                        continue;
                    }
                    else
                    {
                        _11509 = 2;
                        _11515 = _9801;
                        break;
                    }
                }
            }
            float _11523;
            float _11525;
            float _11526;
            float _11527;
            switch (_11509)
            {
                case 0:
                {
                    _11523 = _9751;
                    _11525 = _9798;
                    _11526 = _9757;
                    _11527 = _9756;
                    break;
                }
                case 1:
                {
                    _11523 = _11515;
                    _11525 = _9798;
                    _11526 = _9757;
                    _11527 = _9756;
                    break;
                }
                case 2:
                {
                    discard;
                    return;
                }
                default:
                {
                    _11523 = _11524;
                    _11525 = _11524;
                    _11526 = _11524;
                    _11527 = _11524;
                    break;
                }
            }
            _9803 = _11523;
            _9804 = _11525;
            _9805 = _11526;
            _9806 = _11527;
        }
        else
        {
            _9803 = -1.0f;
            _9804 = 0.0f;
            _9805 = 0.0f;
            _9806 = 0.0f;
        }
        float _11518;
        uint _11519;
        float _11520;
        float _11521;
        float _11522;
        if (0.0f <= _9803)
        {
            float _9810 = _9805 - _334;
            float _9812 = (0.0005000000237487256526947021484375f + _9805) - _334;
            float _9814 = _9806 - _333;
            float _9818 = (0.0005000000237487256526947021484375f + _9806) - _333;
            uint _9821 = _107 >> 5u;
            uint _9822 = _9821 << 2u;
            uint _9825 = ByteAddressMask(_9821 + 55u, 4u);
            bool _9828 = int(_35.Load<uint>(_9825 * 4 + 0)) < int(0u);
            uint _9831 = min((_9828 ? 606783u : _35.Load<uint>(_9825 * 4 + 0)), 999999u);
            uint _9833 = min(_35.Load<uint>(_9825 * 4 + 0), 2097151u);
            float _9844 = asfloat(raw_at(_9831).Load<uint>(((1928u + (_9828 ? (_35.Load<uint>(_9825 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9833, 4u) * 4 + 0))) >> 2u) * 4 + 0));
            uint _9850 = min(_35.Load<uint>(ByteAddressMask(_9821 + 137u, 4u) * 4 + 0), 999999u);
            float4 _9854 = tex_at(_9850).SampleLevel(sampler_at(66u), float2(0.5f * _9814, 0.5f * _9812), 0.0f);
            float4 _9858 = tex_at(_9850).SampleLevel(sampler_at(66u), float2(0.5f * _9818, 0.5f * _9810), 0.0f);
            precise float _9862 = _9803 * _9803;
            precise float _9863 = _9862 * _9862;
            float _9864 = 0.039999999105930328369140625f * _9863;
            precise float _9884 = 1.0f / mad(_9863, -0.5f, 1.0f);
            uint _9885 = asuint(_9884);
            float _9889 = mad(-0.5f, _9863, tex_at(_9850).SampleLevel(sampler_at(66u), float2(mad(_9864, (-0.5f) + _9854.x, _9814) * 2.0f, mad(_9864, (-0.5f) + _9854.y, _9812) * 2.0f), 0.0f).z);
            float _9890 = asfloat(isinf(_9884) ? (2147483647u & _9885) : _9885);
            float _9895 = mad(-0.5f, _9863, tex_at(_9850).SampleLevel(sampler_at(66u), float2(mad(_9864, (-0.5f) + _9858.x, _9818) * 2.0f, mad(_9864, (-0.5f) + _9858.y, _9810) * 2.0f), 0.0f).z);
            float _9902 = _9844 * (_9804 - clamp((_9889 == 0.0f) ? 0.0f : (_9890 * _9889), 0.0f, 1.0f));
            float _9903 = _9844 * (_9804 - clamp((_9895 == 0.0f) ? 0.0f : (_9890 * _9895), 0.0f, 1.0f));
            float _9906 = mad(_9903, _9903, _9902 * _9902);
            float _9909 = 1.0f - sqrt(_9906);
            float _9912 = rsqrt(mad(_9909, _9909, _9906));
            float _9913 = mad(_9902 * _9652, _9912, _9553);
            float _9914 = mad(_9903 * _9652, _9912, _9552);
            float _9915 = mad(_9909 * _9652, _9912, _9554);
            precise float _9921 = (-0.0f) - _9642;
            float _9926 = rsqrt(max(mad(_9915, _9915, mad(_9914, _9914, _9913 * _9913)), 1.1754943508222875079687365372222e-38f));
            _11518 = mad(mad((_9736 * _9652) * _9803, _9568, _9921), _9652, _9642);
            _11519 = asuint(mad(_9652, 0.100000001490116119384765625f - _9649, _9649));
            _11520 = _9915 * _9926;
            _11521 = _9913 * _9926;
            _11522 = _9914 * _9926;
        }
        else
        {
            _11518 = _9642;
            _11519 = _9650;
            _11520 = _9554;
            _11521 = _9553;
            _11522 = _9552;
        }
        _9930 = _11518;
        _9931 = _11519;
        _9932 = _11520;
        _9933 = _11521;
        _9934 = _11522;
    }
    uint _9935 = _107 >> 5u;
    uint _9939 = ByteAddressMask(_9935 + 55u, 4u);
    bool _9942 = int(_35.Load<uint>(_9939 * 4 + 0)) < int(0u);
    uint _9945 = min((_9942 ? 606783u : _35.Load<uint>(_9939 * 4 + 0)), 999999u);
    uint _9947 = min(_35.Load<uint>(_9939 * 4 + 0), 2097151u);
    uint _9955 = (1932u + (_9942 ? (_35.Load<uint>(_9939 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9947, 4u) * 4 + 0))) >> 2u;
    float2 _9962 = asfloat(uint2(raw_at(_9945).Load<uint>(_9955 * 4 + 0), raw_at(_9945).Load<uint>((_9955 + 1u) * 4 + 0)));
    float _9966 = clamp(mad(_8766, _9962.x, _9962.y), 0.0f, 1.0f);
    float _10170;
    float _10171;
    float _10172;
    if ((0.0f < _9966) || (0.0f > _9966))
    {
        float _9970 = _462 + _459;
        float _9971 = _465 + _459;
        uint _9973 = _107 >> 5u;
        uint _9974 = _9973 << 2u;
        uint _9977 = ByteAddressMask(_9973 + 55u, 4u);
        bool _9980 = int(_35.Load<uint>(_9977 * 4 + 0)) < int(0u);
        uint _9983 = min((_9980 ? 606783u : _35.Load<uint>(_9977 * 4 + 0)), 999999u);
        uint _9985 = min(_35.Load<uint>(_9977 * 4 + 0), 2097151u);
        uint _9993 = (1940u + (_9980 ? (_35.Load<uint>(_9977 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_9985, 4u) * 4 + 0))) >> 2u;
        float4 _10006 = asfloat(uint4(raw_at(_9983).Load<uint>(_9993 * 4 + 0), raw_at(_9983).Load<uint>((_9993 + 1u) * 4 + 0), raw_at(_9983).Load<uint>((_9993 + 2u) * 4 + 0), raw_at(_9983).Load<uint>((_9993 + 3u) * 4 + 0)));
        float _10007 = _10006.x;
        float _10008 = _10006.y;
        uint _10009 = asuint(_10008);
        float _10010 = _10006.z;
        precise float _10012 = 1.0f / _10008;
        uint _10013 = asuint(_10012);
        uint _10015 = (_10009 & 8388607u) | 8388608u;
        uint _10017 = 23u & 31u;
        uint _10036 = _10013 - uint(int(round(float(int(_10015 * ((_10013 & 8388607u) | 8388608u))) * ((asfloat(_10013 & 2147483647u) * asfloat(_10009 & 2139095040u)) * 1.1920928955078125e-07f))));
        uint _10040 = (_10015 * ((_10036 & 8388607u) | 8388608u)) << 1u;
        float _10050 = _10007 * _8766;
        precise float _10057 = 1.0f / (_10007 * (1.0f + floor((_10050 == 0.0f) ? 0.0f : (_10050 * asfloat(((spvBitfieldUExtract(_10009, _10017, min((8u & 31u), (32u - _10017))) - 1u) <= 250u) ? ((_10036 - uint(int(_10040) > int(_10015))) + uint(int(_10040) < int(-_10015))) : _10013)))));
        precise float _10058 = _9970 * _10057;
        precise float _10061 = _9971 * _10057;
        float4 _10073 = tex_at(min(_35.Load<uint>(ByteAddressMask(_9973 + 137u, 4u) * 4 + 0), 999999u)).SampleLevel(sampler_at(66u), float2((_9970 == 0.0f) ? 0.0f : _10058, (_9971 == 0.0f) ? 0.0f : _10061), 0.0f);
        float _10076 = _10073.y;
        float _10078 = (0.0f <= _9932) ? 1.0f : (-1.0f);
        float _10080 = _10078 * _9934;
        precise float _10081 = 1.0f / (_10078 + _9932);
        precise float _10083 = _10081 * _9933;
        float _10085 = (_9933 == 0.0f) ? 0.0f : _10083;
        float _10086 = mad(_10080 * _9934, _10081, -1.0f);
        float _10087 = _10085 * _9934;
        precise float _10088 = (-0.0f) - _10078;
        float _10089 = mad(_10085, _9933, _10088);
        float _10092 = _10087 * _10078;
        float _10097 = mad(_9933, _8575, mad(_10089, _8555, _8564 * _10087));
        float _10098 = mad(_10080, _8575, mad(_10092, _8555, _8564 * _10086));
        float _10099 = mad(_9932, _8575, mad(_9933, _8555, _8564 * _9934));
        float _10104 = rsqrt(max(mad(_10099, _10099, mad(_10098, _10098, _10097 * _10097)), 1.1754943508222875079687365372222e-38f));
        float _10107 = _10104 * _10099;
        float _10110 = _10076 - trunc(_10076);
        float _10113 = (_10110 - round(_10110)) * 6.283185482025146484375f;
        float _10115 = sin(_10113);
        float _10116 = cos(_10113);
        float _10118 = mad(_10116, _10104 * _10098, _10115 * (_10104 * _10097));
        float _10119 = _10118 * _10118;
        precise float _10121 = 1.0f / mad(_10107, _10107, _10119);
        precise float _10122 = _10119 * _10121;
        precise float _10125 = (-0.0f) - _10119;
        float _10127 = mad(mad(_10125, _10121, 1.0f), _10073.x, (_10119 == 0.0f) ? 0.0f : _10122);
        float _10129 = asfloat(_9931) - _10010;
        float _10131 = sqrt(_10127);
        float _10132 = sqrt(1.0f - _10127);
        float _10133 = _10132 * _10116;
        float _10134 = _10132 * _10115;
        precise float _10139 = (-0.0f) - _10010;
        precise float _10140 = 1.0f / _10139;
        uint _10141 = asuint(_10140);
        float _10144 = mad(_10131, _9933, mad(_10134, _10089, _10133 * _10092));
        float _10145 = mad(_10131, _9934, mad(_10134, _10087, _10133 * _10086));
        float _10146 = mad(_10131, _9932, mad(_10134, _9933, _10133 * _10080));
        float _10158 = rsqrt(mad(_10146, _10146, mad(_10145, _10145, _10144 * _10144)));
        float _10160 = _10006.w * ((_10073.z * _9966) * clamp((_10129 == 0.0f) ? 0.0f : (asfloat(isinf(_10140) ? (2147483647u & _10141) : _10141) * _10129), 0.0f, 1.0f));
        precise float _10161 = (-0.0f) - _9934;
        precise float _10163 = (-0.0f) - _9933;
        precise float _10165 = (-0.0f) - _9932;
        _10170 = mad(mad(_10158, _10146, _10165), _10160, _9932);
        _10171 = mad(mad(_10158, _10144, _10163), _10160, _9933);
        _10172 = mad(mad(_10158, _10145, _10161), _10160, _9934);
    }
    else
    {
        _10170 = _9932;
        _10171 = _9933;
        _10172 = _9934;
    }
    float _10173 = mad(_5239 * (0.0199999995529651641845703125f * _5428), _5216.z + ((-1.0f) + _5117), mad(_5240 * (0.0199999995529651641845703125f * _5424), _5216.w + ((-1.0f) + _5130), mad(_5237 * (0.0199999995529651641845703125f * _5420), _5216.x + ((-1.0f) + _5097), (_5238 * (0.0199999995529651641845703125f * _5416)) * (_5216.y + ((-1.0f) + _5107))))) * _9567;
    precise float _10177 = (-0.0f) - clamp(50.0f * _10173, 0.0f, 1.0f);
    uint _10179 = _107 >> 5u;
    uint _10180 = _10179 << 2u;
    uint _10185 = ByteAddressMask(_10179 + 50u, 4u);
    bool _10188 = int(_35.Load<uint>(_10185 * 4 + 0)) < int(0u);
    uint _10191 = min((_10188 ? 606783u : _35.Load<uint>(_10185 * 4 + 0)), 999999u);
    uint _10193 = min(_35.Load<uint>(_10185 * 4 + 0), 2097151u);
    uint _10198 = _10188 ? (_35.Load<uint>(_10185 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_10193, 4u) * 4 + 0);
    float _10204 = asfloat(raw_at(_10191).Load<uint>(((800u + _10198) >> 2u) * 4 + 0));
    uint _10206 = (384u + _10198) >> 2u;
    float4 _10219 = asfloat(uint4(raw_at(_10191).Load<uint>(_10206 * 4 + 0), raw_at(_10191).Load<uint>((_10206 + 1u) * 4 + 0), raw_at(_10191).Load<uint>((_10206 + 2u) * 4 + 0), raw_at(_10191).Load<uint>((_10206 + 3u) * 4 + 0)));
    uint _10225 = (400u + _10198) >> 2u;
    float4 _10238 = asfloat(uint4(raw_at(_10191).Load<uint>(_10225 * 4 + 0), raw_at(_10191).Load<uint>((_10225 + 1u) * 4 + 0), raw_at(_10191).Load<uint>((_10225 + 2u) * 4 + 0), raw_at(_10191).Load<uint>((_10225 + 3u) * 4 + 0)));
    float _10240 = _10238.y;
    uint _10243 = _336 >> 5u;
    uint _10247 = ByteAddressMask(_10243 + 1u, 4u);
    bool _10250 = int(_35.Load<uint>(_10247 * 4 + 0)) < int(0u);
    uint _10254 = min((_10250 ? 606783u : _35.Load<uint>(_10247 * 4 + 0)), 999999u);
    uint _10258 = ((_10250 ? (_35.Load<uint>(_10247 * 4 + 0) << 4u) : 0u) + 464u) >> 2u;
    float3 _10268 = asfloat(uint3(raw_at(_10254).Load<uint>(_10258 * 4 + 0), raw_at(_10254).Load<uint>((_10258 + 1u) * 4 + 0), raw_at(_10254).Load<uint>((_10258 + 2u) * 4 + 0)));
    float _10269 = _10268.x;
    uint _10271 = asuint(_10268.y);
    float _10272 = _10268.z;
    uint _10284 = ByteAddressMask(_10179 + 131u, 4u);
    uint3 _10290 = uint3(_35.Load<uint>(_10284 * 4 + 0), _548, _35.Load<uint>((_10284 + 2u) * 4 + 0));
    float4 _10296 = tex_at(min(_10290.x, 999999u)).SampleLevel(sampler_at(64u), float2(mad(_10219.y, _462, _10219.w), mad(_10219.z, _465, _10238.x)), 0.0f);
    float _10298 = _10296.x;
    float _10310 = mad(_5801, _4660 - COLOR_2.w, COLOR_2.w);
    float _10320;
    if (_10271 != 4785u)
    {
        _10320 = 0.0f;
    }
    else
    {
        _10320 = clamp(8.0f * ((-0.125f) + _10310), 0.0f, 1.0f);
    }
    float _10322 = max(_5401, _10170);
    bool _10330 = (_5282 < 0.0f) || (_5282 > 0.0f);
    uint _10333 = _107 >> 5u;
    uint _10334 = _10333 << 2u;
    uint _10337 = ByteAddressMask(_10333 + 50u, 4u);
    bool _10340 = int(_35.Load<uint>(_10337 * 4 + 0)) < int(0u);
    uint _10343 = min((_10340 ? 606783u : _35.Load<uint>(_10337 * 4 + 0)), 999999u);
    uint _10345 = min(_35.Load<uint>(_10337 * 4 + 0), 2097151u);
    uint _10350 = _10340 ? (_35.Load<uint>(_10337 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_10345, 4u) * 4 + 0);
    uint _10353 = (500u + _10350) >> 2u;
    float2 _10360 = asfloat(uint2(raw_at(_10343).Load<uint>(_10353 * 4 + 0), raw_at(_10343).Load<uint>((_10353 + 1u) * 4 + 0)));
    uint _10367 = (536u + _10350) >> 2u;
    float4 _10380 = asfloat(uint4(raw_at(_10343).Load<uint>(_10367 * 4 + 0), raw_at(_10343).Load<uint>((_10367 + 1u) * 4 + 0), raw_at(_10343).Load<uint>((_10367 + 2u) * 4 + 0), raw_at(_10343).Load<uint>((_10367 + 3u) * 4 + 0)));
    float _10381 = _10380.x;
    float _10382 = _10380.y;
    uint _10384 = asuint(_10380.z);
    uint _10386 = asuint(_10380.w);
    uint _10389 = (764u + _10350) >> 2u;
    float4 _10402 = asfloat(uint4(raw_at(_10343).Load<uint>(_10389 * 4 + 0), raw_at(_10343).Load<uint>((_10389 + 1u) * 4 + 0), raw_at(_10343).Load<uint>((_10389 + 2u) * 4 + 0), raw_at(_10343).Load<uint>((_10389 + 3u) * 4 + 0)));
    float _10403 = _10402.x;
    float _10404 = _10402.y;
    uint _10409 = (780u + _10350) >> 2u;
    float2 _10416 = asfloat(uint2(raw_at(_10343).Load<uint>(_10409 * 4 + 0), raw_at(_10343).Load<uint>((_10409 + 1u) * 4 + 0)));
    float _10417 = _10416.x;
    precise float _10422 = (-0.0f) - spvUnpackHalf2x16(asuint(_10360.x) >> 16u).x;
    precise float _10426 = 1.0f - _10382;
    float2 _10429 = spvUnpackHalf2x16(_10384 & 65535u);
    float _10430 = _10429.x;
    float4 _10444 = tex_at(min(_35.Load<uint>(ByteAddressMask(_10333 + 98u, 4u) * 4 + 0), 999999u)).SampleLevel(sampler_at(66u), float2(mad(_10381, _462, 0.5f), mad(_10381, _465, 0.5f)), 0.0f);
    float _10446 = _10444.x;
    float _10447 = _10444.y;
    precise float _10448 = 1.0f / _10426;
    uint _10449 = asuint(_10448);
    precise float _10450 = 1.0f - _10403;
    precise float _10451 = 1.0f - _10404;
    float _10452 = _10322 - _10403;
    float _10453 = _10322 - _10404;
    float2 _10456 = spvUnpackHalf2x16(_10386 & 65535u);
    float _10457 = _10456.x;
    precise float _10458 = 1.0f / _10451;
    uint _10459 = asuint(_10458);
    precise float _10467 = 1.0f / _10450;
    uint _10468 = asuint(_10467);
    float _10470 = clamp(_10416.y * (0.5f - (0.5f * _10173)), 0.0f, 1.0f);
    float _10499 = max(min(_10447, _10430), min(max(_10447, _10430), spvUnpackHalf2x16(_10384 >> 16u).x)) - _10382;
    float _10505 = clamp((_10499 == 0.0f) ? 0.0f : (asfloat(isinf(_10448) ? (2147483647u & _10449) : _10449) * _10499), 0.0f, 1.0f);
    precise float _10510 = (-0.0f) - _10505;
    float _10590;
    float _10591;
    if (4785u == _10271)
    {
        float _10520 = _10269 * clamp(1.33333337306976318359375f * ((-0.25f) + _10310), 0.0f, 1.0f);
        float _11516;
        float _11517;
        if (0.125f >= _10310)
        {
            float _10524 = clamp(8.0f * _10310, 0.0f, 1.0f);
            uint _10526 = _107 >> 5u;
            uint _10527 = _10526 << 2u;
            uint _10530 = ByteAddressMask(_10526 + 50u, 4u);
            bool _10533 = int(_35.Load<uint>(_10530 * 4 + 0)) < int(0u);
            uint _10536 = min((_10533 ? 606783u : _35.Load<uint>(_10530 * 4 + 0)), 999999u);
            uint _10538 = min(_35.Load<uint>(_10530 * 4 + 0), 2097151u);
            uint _10550 = asuint(asfloat(raw_at(_10536).Load<uint>(((860u + (_10533 ? (_35.Load<uint>(_10530 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_10538, 4u) * 4 + 0))) >> 2u) * 4 + 0)));
            float2 _10552 = spvUnpackHalf2x16(_10550 >> 16u);
            float _10553 = _10552.x;
            float _10558 = ((-1.0f) + _10524) + spvUnpackHalf2x16(_10550).x;
            precise float _10576 = 1.0f / spvUnpackHalf2x16(_10550 & 65535u).x;
            uint _10577 = asuint(_10576);
            _11516 = max(_10524, clamp(mad(tex_at(min(_35.Load<uint>(ByteAddressMask(_10526 + 133u, 4u) * 4 + 0), 999999u)).SampleLevel(sampler_at(66u), float2(_10553 * _462, _10553 * _465), 0.0f).x, clamp((_10558 == 0.0f) ? 0.0f : (asfloat(isinf(_10576) ? (2147483647u & _10577) : _10577) * _10558), 0.0f, 1.0f), _10524), 0.0f, 1.0f));
            _11517 = _10520;
        }
        else
        {
            _11516 = 1.0f;
            _11517 = _10520;
        }
        _10590 = _11516;
        _10591 = _11517;
    }
    else
    {
        _10590 = 1.0f;
        _10591 = _10269 * _10310;
    }
    float2 _10592 = spvUnpackHalf2x16(asuint(_10360.y) >> 16u);
    float _10593 = _10592.x;
    precise float _10594 = (-0.0f) - _10593;
    float _10595 = 0.503921568393707275390625f + _10594;
    float _10598 = mad(mad(_10177, _9567, 1.0f), 0.60000002384185791015625f, 0.4000000059604644775390625f);
    precise float _10602 = 1.0f - _10417;
    float _10606 = _5401 - _10417;
    precise float _10607 = 1.0f / _10602;
    uint _10608 = asuint(_10607);
    uint _10617 = _107 >> 5u;
    uint _10618 = _10617 << 2u;
    uint _10621 = ByteAddressMask(_10617 + 50u, 4u);
    bool _10624 = int(_35.Load<uint>(_10621 * 4 + 0)) < int(0u);
    uint _10627 = min((_10624 ? 606783u : _35.Load<uint>(_10621 * 4 + 0)), 999999u);
    uint _10629 = min(_35.Load<uint>(_10621 * 4 + 0), 2097151u);
    uint _10634 = _10624 ? (_35.Load<uint>(_10621 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_10629, 4u) * 4 + 0);
    uint _10637 = (836u + _10634) >> 2u;
    float2 _10644 = asfloat(uint2(raw_at(_10627).Load<uint>(_10637 * 4 + 0), raw_at(_10627).Load<uint>((_10637 + 1u) * 4 + 0)));
    uint _10649 = (852u + _10634) >> 2u;
    float2 _10656 = asfloat(uint2(raw_at(_10627).Load<uint>(_10649 * 4 + 0), raw_at(_10627).Load<uint>((_10649 + 1u) * 4 + 0)));
    uint _10658 = asuint(_10656.x);
    uint _10660 = asuint(_10656.y);
    uint _10663 = (824u + _10634) >> 2u;
    float3 _10673 = asfloat(uint3(raw_at(_10627).Load<uint>(_10663 * 4 + 0), raw_at(_10627).Load<uint>((_10663 + 1u) * 4 + 0), raw_at(_10627).Load<uint>((_10663 + 2u) * 4 + 0)));
    uint _10683 = _95 >> 5u;
    uint _10687 = ByteAddressMask(_10683 + 2u, 4u);
    uint4 _10693 = uint4(_35.Load<uint>(_10687 * 4 + 0), _548, _548, _35.Load<uint>((_10687 + 3u) * 4 + 0));
    uint _10694 = _10693.x;
    bool _10695 = int(_10694) < int(0u);
    uint _10698 = min((_10695 ? 606783u : _10694), 999999u);
    uint _10700 = min(_10694, 2097151u);
    uint _10711 = asuint(asfloat(raw_at(_10698).Load<uint>(((12u + (_10695 ? (_10694 << 4u) : _39.Load<uint>(ByteAddressMask(_10700, 4u) * 4 + 0))) >> 2u) * 4 + 0)));
    uint _10717 = _10693.w;
    bool _10718 = int(_10717) < int(0u);
    uint _10721 = min((_10718 ? 606783u : _10717), 999999u);
    uint _10723 = min(_10717, 2097151u);
    uint _10730 = (68u + (_10718 ? (_10717 << 4u) : _39.Load<uint>(ByteAddressMask(_10723, 4u) * 4 + 0))) >> 2u;
    float2 _10737 = asfloat(uint2(raw_at(_10721).Load<uint>(_10730 * 4 + 0), raw_at(_10721).Load<uint>((_10730 + 1u) * 4 + 0)));
    precise float _10742 = 1.0f / _10644.y;
    precise float _10748 = (-0.0f) - spvUnpackHalf2x16(_10660).x;
    precise float _10749 = spvUnpackHalf2x16(_10660 >> 16u).x + _10748;
    float _10750 = _10591 - _10673.z;
    float _10751 = _10591 - _10673.y;
    precise float _10752 = 1.0f / _10644.x;
    precise float _10753 = 1.0f / _10749;
    uint _10754 = asuint(_10753);
    precise float _10755 = _10750 * _10742;
    float2 _10762 = spvUnpackHalf2x16(_10658);
    float _10763 = _10762.x;
    precise float _10764 = (-0.0f) - _10763;
    precise float _10766 = _10751 * _10752;
    float _10770 = clamp((_10750 == 0.0f) ? 0.0f : _10755, 0.0f, 1.0f) + _10748;
    float _10779 = clamp(max(spvUnpackHalf2x16(_10658 & 65535u).x, mad(spvUnpackHalf2x16(_10658 >> 16u).x + _10764, clamp((_10751 == 0.0f) ? 0.0f : _10766, 0.0f, 1.0f), _10763)), 0.0f, 1.0f);
    float _10785 = _10595 * _10779;
    float _10787 = clamp(_10673.x * clamp((_10770 == 0.0f) ? 0.0f : (asfloat(isinf(_10753) ? (2147483647u & _10754) : _10754) * _10770), 0.0f, 1.0f), 0.0f, 1.0f);
    uint _10790 = ByteAddressMask(_10617 + 55u, 4u);
    bool _10793 = int(_35.Load<uint>(_10790 * 4 + 0)) < int(0u);
    uint _10796 = min((_10793 ? 606783u : _35.Load<uint>(_10790 * 4 + 0)), 999999u);
    uint _10798 = min(_35.Load<uint>(_10790 * 4 + 0), 2097151u);
    uint _10803 = _10793 ? (_35.Load<uint>(_10790 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_10798, 4u) * 4 + 0);
    precise float _10812 = (-0.0f) - _10595;
    float _10817 = max(_10330 ? 0.0f : ((mad(mad(_10510, _10505, sqrt(_10505)), _10320, _10505 * _10505) * clamp(mad(_10219.x, max(0.0f, mad(_10320, 2.0f, -1.0f)) * _10505, mad(_10238.w, mad(tex_at(min(_10290.z, 999999u)).SampleLevel(sampler_at(66u), float2(_10272 * (_10204 * _462), _10272 * (_10204 * _465)), 0.0f).x, 2.0f, -1.0f), mad(_10238.z - _10240, _10298, _10240))) * clamp(20.0f * _10298, 0.0f, 1.0f), 0.0f, 1.0f)) * max(clamp((_10452 == 0.0f) ? 0.0f : (asfloat(isinf(_10467) ? (2147483647u & _10468) : _10468) * _10452), 0.0f, 1.0f), _10470 * clamp((_10453 == 0.0f) ? 0.0f : (asfloat(isinf(_10458) ? (2147483647u & _10459) : _10459) * _10453), 0.0f, 1.0f))), max(clamp((_10402.z + clamp(mad(_5401, 64.0f, -63.0f), 0.0f, 1.0f)) * _10402.w, 0.0f, 1.0f), _10470 * clamp((_10606 == 0.0f) ? 0.0f : (asfloat(isinf(_10607) ? (2147483647u & _10608) : _10608) * _10606), 0.0f, 1.0f)) * mad(mad(_10779, _10812, _10787), _10787, _10785));
    uint _10823 = 11u & 31u;
    float _10828 = min(_10590, _10817);
    float _10831 = 0.0039215688593685626983642578125f * float(_10711 & 255u);
    float _10833 = float((asuint(asfloat(raw_at(_10796).Load<uint>(((1520u + _10803) >> 2u) * 4 + 0))) + 19u) & 63u);
    bool _10834 = spvBitfieldUExtract(_10711, _10823, min((1u & 31u), (32u - _10823))) == 1u;
    float _10845 = clamp((mad(_10828, _10598, -0.503921568393707275390625f) + _10593) * 2.0f, 0.0f, 1.0f);
    float _10849 = mad(_10845, _5403 - _10171, _10171);
    float _10850 = mad(_10845, _5410 - _10172, _10172);
    float _10851 = mad(_10845, _5401 - _10170, _10170);
    float _10855 = max(clamp(max(clamp(max(_10330 ? 0.0f : ((clamp(5.0f * (_10170 + _10422), 0.0f, 1.0f) * max(min(_10446, _10457), min(max(_10446, _10457), spvUnpackHalf2x16(_10386 >> 16u).x))) * _10595), _10785) * _10590, 0.0f, 1.0f), _10828 * _10598), 0.0f, 1.0f), _10834 ? 0.0f : (_10831 * _10595));
    precise float _10864 = 1.0f / TEXCOORD_14.w;
    float _10867 = frac(mad(0.067110560834407806396484375f, mad(5.588237762451171875f, _10833, gl_FragCoord.x), 0.005837149918079376220703125f * mad(5.588237762451171875f, _10833, gl_FragCoord.y)));
    precise float _10871 = (-0.0f) - clamp(mad(-10.0f, _10855, 1.0f), 0.0f, 1.0f);
    float _10876 = rsqrt(max(mad(_10851, _10851, mad(_10850, _10850, _10849 * _10849)), 1.1754943508222875079687365372222e-38f));
    precise float _10879 = TEXCOORD_14.x * _10864;
    precise float _10884 = TEXCOORD_14.y * _10864;
    float _10887 = frac(52.98291778564453125f * ((_10867 >= 1.0f) ? 0.999999940395355224609375f : _10867));
    float _10889 = (_10887 >= 1.0f) ? 0.999999940395355224609375f : _10887;
    float _10890 = _10850 * _10876;
    uint _10891 = asuint(_10890);
    float _10892 = _10849 * _10876;
    uint _10893 = asuint(_10892);
    float _10894 = _10851 * _10876;
    uint _10895 = asuint(_10894);
    uint _10896 = QuadReadAcrossX(_9931);
    float _10899 = asfloat(_9931);
    float _10900 = asfloat(_10896) + _10899;
    uint _10902 = QuadReadAcrossX(_8645) + _8645;
    uint _10903 = QuadReadAcrossY(asuint(_10900));
    bool _10908 = 0.0f < (_10900 + asfloat(_10903));
    precise float _10924 = 1.0f / ((abs(_10892) + abs(_10890)) + abs(_10894));
    float _10926 = asfloat(QuadReadLaneAt(_10893, 0u));
    float _10927 = asfloat(QuadReadLaneAt(_10893, 1u)) - _10926;
    float _10929 = asfloat(QuadReadLaneAt(_10893, 2u)) - _10926;
    float _10937 = asfloat(QuadReadLaneAt(_10891, 0u));
    float _10938 = asfloat(QuadReadLaneAt(_10891, 1u)) - _10937;
    float _10941 = asfloat(QuadReadLaneAt(_10891, 2u)) - _10937;
    float _10944 = asfloat(QuadReadLaneAt(_10895, 0u));
    float _10945 = asfloat(QuadReadLaneAt(_10895, 1u)) - _10944;
    float _10947 = asfloat(QuadReadLaneAt(_10895, 2u)) - _10944;
    precise float _10949 = (-0.0f) - _10924;
    precise float _10950 = _10894 * _10949;
    uint _10954 = asuint(clamp((_10894 == 0.0f) ? 0.0f : _10950, 0.0f, 1.0f));
    precise float _10956 = _10890 * _10924;
    precise float _10959 = _10892 * _10924;
    uint _10966 = _10954 ^ 2147483648u;
    uint _10984 = uint(mad(2047.5f, mad(_10890, _10924, asfloat((0.0f <= ((_10890 == 0.0f) ? 0.0f : _10956)) ? _10954 : _10966)), 2047.5f));
    uint _11011;
    uint _11012;
    if (_10902 != (-QuadReadAcrossY(_10902)))
    {
        _11011 = _10908 ? 27u : 26u;
        _11012 = asuint(_10908 ? (0.0039215688593685626983642578125f * float(((uint(15.0f * clamp(mad(0.13333334028720855712890625f, _10889, (-0.066666670143604278564453125f) + _10899), 0.0f, 1.0f)) << 4u) | _8645) & 255u)) : (0.0039215688593685626983642578125f * float(_8645)));
    }
    else
    {
        _11011 = _10908 ? 5u : 0u;
        _11012 = _10908 ? _9931 : 0u;
    }
    uint _11013 = (uint(mad(2047.5f, mad(_10892, _10924, asfloat((0.0f <= ((_10892 == 0.0f) ? 0.0f : _10959)) ? _10954 : _10966)), 2047.5f)) << 12u) | _10984;
    uint _11016 = 8u & 31u;
    uint _11021 = 16u & 31u;
    float _11029 = 1.0f - (sqrt(min(0.180000007152557373046875f, (0.15915493667125701904296875f * (mad(_10947, _10947, mad(_10941, _10941, _10929 * _10929)) + mad(_10945, _10945, mad(_10938, _10938, _10927 * _10927)))) * (asfloat(raw_at(_10796).Load<uint>(((1568u + _10803) >> 2u) * 4 + 0)) + 1.0f))) + clamp(mad(_8822.x, _9646, clamp(mad((_8288.z * (_8212 * (1.0f - COLOR.w))) * (_8288.w + mad(0.07209999859333038330078125f, _8337 ? (1.0f - _5674) : _5674, mad(0.2125000059604644775390625f, _8337 ? (1.0f - _5672) : _5672, 0.7153999805450439453125f * (_8337 ? (1.0f - _5673) : _5673)))), mad(_8310.z, _5712, mad(_8310.w, _5799, mad(_8310.x, _5709, _8310.y * _5798))), mad(_5801, _4659, _8210)), 0.0f, 1.0f)), 0.0f, 1.0f));
    uint _11044 = _107 >> 5u;
    uint _11048 = ByteAddressMask(_11044 + 55u, 4u);
    bool _11051 = int(_35.Load<uint>(_11048 * 4 + 0)) < int(0u);
    uint _11054 = min((_11051 ? 606783u : _35.Load<uint>(_11048 * 4 + 0)), 999999u);
    uint _11056 = min(_35.Load<uint>(_11048 * 4 + 0), 2097151u);
    uint _11064 = (1728u + (_11051 ? (_35.Load<uint>(_11048 * 4 + 0) << 4u) : _39.Load<uint>(ByteAddressMask(_11056, 4u) * 4 + 0))) >> 2u;
    float2 _11071 = asfloat(uint2(raw_at(_11054).Load<uint>(_11064 * 4 + 0), raw_at(_11054).Load<uint>((_11064 + 1u) * 4 + 0)));
    float _11072 = _11071.x;
    precise float _11074 = _11071.y - _11072;
    float _11075 = max(max(_8317, _8274), _8318) - _11072;
    float _11076 = mad(_10889, 0.007843137718737125396728515625f, -0.0039215688593685626983642578125f);
    precise float _11079 = 1.0f / _11074;
    uint _11080 = asuint(_11079);
    precise float _11084 = 1.0f / (2.879520893096923828125f * _8419);
    precise float _11094 = (-0.0f) - clamp((_11075 == 0.0f) ? 0.0f : (asfloat(isinf(_11079) ? (2147483647u & _11080) : _11080) * _11075), 0.0f, 1.0f);
    precise float _11096 = _9930 * _11084;
    float _11098 = (_9930 == 0.0f) ? 0.0f : _11096;
    SV_Target.x = _8317;
    SV_Target.y = _8274;
    SV_Target.z = _8318;
    SV_Target.w = 0.0039215688593685626983642578125f * float(_11011);
    SV_Target_1.x = clamp(_11029, 0.0f, 1.0f);
    SV_Target_1.y = 0.0039215688593685626983642578125f * float(_10984 & 255u);
    SV_Target_1.z = 0.0039215688593685626983642578125f * float(spvBitfieldUExtract(_11013, _11016, min((8u & 31u), (32u - _11016))));
    SV_Target_1.w = 0.0039215688593685626983642578125f * float(spvBitfieldUExtract(_11013, _11021, min((8u & 31u), (32u - _11021))));
    float _11118 = sqrt(1.0f - sqrt(mad(_11094, mad(0.039999999105930328369140625f, _5801, mad(clamp(mad(_8460.z, 0.039999999105930328369140625f, 0.039999999105930328369140625f), 0.0f, 1.0f), _5712, mad(clamp(mad(_8460.w, 0.039999999105930328369140625f, 0.039999999105930328369140625f), 0.0f, 1.0f), _5799, mad(clamp(mad(_8460.x, 0.039999999105930328369140625f, 0.039999999105930328369140625f), 0.0f, 1.0f), _5709, clamp(mad(_8460.y, 0.039999999105930328369140625f, 0.039999999105930328369140625f), 0.0f, 1.0f) * _5798)))), 1.0f)));
    SV_Target_2.x = _11118;
    SV_Target_2.y = _11118;
    SV_Target_2.z = _11118;
    SV_Target_2.w = asfloat((0u != _11011) ? _11012 : 1056964608u);
    SV_Target_3.x = clamp(clamp(mad(asfloat((2147483648u & asuint(_11098)) | (2147483647u & asuint(sqrt(abs(_11098))))), 0.5f, 0.5f), 0.0f, 1.0f) + _11076, 0.0f, 1.0f);
    SV_Target_3.y = clamp(_11076 + min(max(mad(_10871, max(asfloat(raw_at(_10627).Load<uint>(((352u + _10634) >> 2u) * 4 + 0)), _10834 ? _10831 : 0.0f), _10855), -1.0f), 1.0f), 0.0f, 1.0f);
    SV_Target_3.z = 1.0f;
    SV_Target_3.w = 1.0f;
    SV_Target_4.x = (((TEXCOORD_14.x == 0.0f) ? 0.0f : _10879) - gl_FragCoord.x) + (_10737.x * 0.5f);
    SV_Target_4.y = (((TEXCOORD_14.y == 0.0f) ? 0.0f : _10884) - gl_FragCoord.y) + (_10737.y * 0.5f);
}

[earlydepthstencil]
SPIRV_Cross_Output main(SPIRV_Cross_Input stage_input)
{
    gl_FragCoord = stage_input.gl_FragCoord;
    COLOR = stage_input.COLOR;
    COLOR_1 = stage_input.COLOR_1;
    COLOR_2 = stage_input.COLOR_2;
    COLOR_3 = stage_input.COLOR_3;
    TEXCOORD_1 = stage_input.TEXCOORD_1;
    TEXCOORD_15 = stage_input.TEXCOORD_15;
    TEXCOORD = stage_input.TEXCOORD;
    TEXCOORD_2 = stage_input.TEXCOORD_2;
    TEXCOORD_16 = stage_input.TEXCOORD_16;
    TEXCOORD_3 = stage_input.TEXCOORD_3;
    TEXCOORD_4 = stage_input.TEXCOORD_4;
    TEXCOORD_5 = stage_input.TEXCOORD_5;
    TEXCOORD_6 = stage_input.TEXCOORD_6;
    TEXCOORD_7 = stage_input.TEXCOORD_7;
    TEXCOORD_8 = stage_input.TEXCOORD_8;
    TEXCOORD_10 = stage_input.TEXCOORD_10;
    TEXCOORD_14 = stage_input.TEXCOORD_14;
    frag_main();
    SPIRV_Cross_Output stage_output;
    stage_output.SV_Target = SV_Target;
    stage_output.SV_Target_1 = SV_Target_1;
    stage_output.SV_Target_2 = SV_Target_2;
    stage_output.SV_Target_3 = SV_Target_3;
    stage_output.SV_Target_4 = SV_Target_4;
    return stage_output;
}

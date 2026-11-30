use slang_auto::{CompilerOption, GlobalSession, SessionDesc, TargetDesc};
use std::{fs, path::PathBuf, process::Command};

// Exercise the resource-argument specialization fixed by Slang 2026.23 (#14654).
// Each entry mixes scalar and vector accesses so an incorrectly shared buffer
// view produces invalid SPIR-V, rather than merely changing instruction names.
const BUFFERS: &str = r#"
ByteAddressBuffer source;
RWByteAddressBuffer destination;
RWStructuredBuffer<float> output;

uint scalar(ByteAddressBuffer buffer) { return buffer.Load(0); }
float2 vector(ByteAddressBuffer buffer) { return buffer.Load<float2>(8); }
[noinline] uint scalarNoInline(ByteAddressBuffer buffer) { return buffer.Load(4); }
[noinline] void store(RWByteAddressBuffer buffer, uint value) { buffer.Store(0, value); }
float textureAndBuffer(Texture2D<float4> texture, ByteAddressBuffer buffer)
{
    uint width, height;
    texture.GetDimensions(width, height);
    return float(width + height + buffer.Load(0));
}

[shader("compute")] [numthreads(1, 1, 1)]
void scalarHelper(uint3 id : SV_DispatchThreadID)
{
    float2 pair = source.Load<float2>(8);
    output[id.x] = float(scalar(ResourceDescriptorHeap[id.y])) + pair.x + pair.y;
}
[shader("compute")] [numthreads(1, 1, 1)]
void vectorHelper(uint3 id : SV_DispatchThreadID)
{
    float2 pair = vector(ResourceDescriptorHeap[id.y]);
    output[id.x] = pair.x + pair.y + float(source.Load(0));
}
[shader("compute")] [numthreads(1, 1, 1)]
void twoHelpers(uint3 id : SV_DispatchThreadID)
{
    float2 pair = vector(ResourceDescriptorHeap[id.y]);
    output[id.x] = pair.x + pair.y + float(scalar(ResourceDescriptorHeap[id.z]));
}
[shader("compute")] [numthreads(1, 1, 1)]
void noInlineHelper(uint3 id : SV_DispatchThreadID)
{
    float2 pair = source.Load<float2>(8);
    output[id.x] = pair.x + pair.y + float(scalarNoInline(ResourceDescriptorHeap[id.y]));
}
[shader("compute")] [numthreads(1, 1, 1)]
void writableHelper(uint3 id : SV_DispatchThreadID)
{
    store(ResourceDescriptorHeap[id.y], id.x);
    destination.Store<float2>(8, float2(id.x, id.z));
}
[shader("compute")] [numthreads(1, 1, 1)]
void mixedResources(uint3 id : SV_DispatchThreadID)
{
    float2 pair = source.Load<float2>(8);
    output[id.x] = pair.x + pair.y
        + textureAndBuffer(ResourceDescriptorHeap[id.y], ResourceDescriptorHeap[id.z]);
}
"#;

const TEXTURES: &str = r#"
RWStructuredBuffer<float4> output;
[shader("compute")] [numthreads(1, 1, 1)]
void sampleHeap(uint3 id : SV_DispatchThreadID)
{
    Texture2D<float4> texture = ResourceDescriptorHeap[NonUniformResourceIndex(id.x)];
    SamplerState sampler = SamplerDescriptorHeap[NonUniformResourceIndex(id.y)];
    output[id.x] = texture.SampleLevel(sampler, float2(0.25, 0.75), 0);
}
"#;

fn compile(source: &str, entry_name: &str, heap: bool, per_target: bool) -> String {
    eprintln!(
        "Slang build: {}",
        slang_auto::build_tag_string().to_string_lossy()
    );
    let global = GlobalSession::new().unwrap();
    let options = if heap {
        vec![CompilerOption::capability(
            global.find_capability("spvDescriptorHeapEXT").unwrap(),
        )]
    } else {
        vec![]
    };
    let target_options = if per_target { options.as_slice() } else { &[] };
    let targets = [
        TargetDesc::spirv().compiler_options(target_options),
        TargetDesc::spirv_asm().compiler_options(target_options),
    ];
    let session = global
        .create_session_desc(
            &SessionDesc::new()
                .targets(&targets)
                .compiler_options(if per_target { &[] } else { &options }),
        )
        .unwrap();
    let module = session
        .load_module_from_source("descriptor_heap", "descriptor_heap.slang", source)
        .unwrap()
        .value;
    let entry = module.find_entry_point(entry_name).unwrap();
    let program = session
        .compose_refs(&[module.as_component_ref(), entry.as_component_ref()])
        .unwrap()
        .value
        .link()
        .unwrap()
        .value;
    let layout = program.layout(0).unwrap().value;
    assert_eq!(layout.entry_point_count(), 1);
    assert_eq!(
        layout.entry_point(0).unwrap().thread_group_size(),
        [1, 1, 1]
    );
    let binary = program.entry_point_code(0, 0).unwrap().value;
    assert_eq!(&binary.as_bytes()[..4], &0x07230203u32.to_le_bytes());
    let assembly = program.entry_point_code(0, 1).unwrap().value;
    let text = assembly.as_str().unwrap();
    assert_eq!(text.contains("SPV_EXT_descriptor_heap"), heap, "{text}");
    validate(binary.as_bytes(), entry_name, heap, per_target);
    text.to_owned()
}

// Explicit opt-in keeps ordinary cargo tests usable without SPIRV-Tools. When
// set, a missing validator or invalid module fails the test (never skips it).
fn validate(binary: &[u8], entry: &str, heap: bool, per_target: bool) {
    let Some(validator) = std::env::var_os("SLANG_AUTO_SPIRV_VAL") else {
        eprintln!("Set SLANG_AUTO_SPIRV_VAL to additionally run spirv-val");
        return;
    };
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("descriptor-heap-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("{entry}-{heap}-{per_target}.spv"));
    fs::write(&path, binary).unwrap();
    let result = Command::new(validator)
        .args(["--target-env", "vulkan1.3"])
        .arg(&path)
        .output()
        .expect("SLANG_AUTO_SPIRV_VAL must name a working spirv-val executable");
    assert!(
        result.status.success(),
        "spirv-val failed for {}:\n{}\n{}",
        path.display(),
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn heap_buffer_arguments_preserve_scalar_and_vector_views() {
    for per_target in [false, true] {
        for entry in [
            "scalarHelper",
            "vectorHelper",
            "twoHelpers",
            "noInlineHelper",
            "writableHelper",
            "mixedResources",
        ] {
            let assembly = compile(BUFFERS, entry, true, per_target);
            assert!(assembly.contains("OpBufferPointerEXT"), "{assembly}");
            assert!(
                assembly.contains("OpTypeRuntimeArray %uint"),
                "Missing scalar buffer view: {assembly}"
            );
            assert!(
                assembly.contains("OpTypeRuntimeArray %v2float"),
                "Missing vector buffer view: {assembly}"
            );
        }
    }
}

#[test]
fn texture_and_sampler_heaps_accept_nonuniform_indices() {
    for per_target in [false, true] {
        let assembly = compile(TEXTURES, "sampleHeap", true, per_target);
        // EXT heap accesses are nonuniform by default, unlike descriptor arrays.
        // See shader-slang/slang#12116 and SPV_EXT_descriptor_heap.
        assert!(!assembly.contains("NonUniform"), "{assembly}");
        assert!(assembly.contains("BuiltIn SamplerHeapEXT"), "{assembly}");
        assert!(assembly.contains("BuiltIn ResourceHeapEXT"), "{assembly}");
    }
}

#[test]
fn descriptor_arrays_remain_available_without_heap_capability() {
    let assembly = compile(TEXTURES, "sampleHeap", false, false);
    assert!(assembly.contains("NonUniform"), "{assembly}");
    assert!(assembly.contains("DescriptorSet"), "{assembly}");
}

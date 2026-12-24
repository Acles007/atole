//! COM IIDs and CLSIDs verified against Windows SDK `10.0.26100.0` (`d3d12.h` / `d3dcommon.h`)
//! and `refs/mesh-hybrid-cpp/src/proxy/pso_cache_identity.h`.

use windows_sys::core::GUID;

/// `{00000000-0000-0000-c000-000000000046}`
pub const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);

/// `{c4fec28f-7966-4e95-9f94-f431cb56c3b8}`
pub const IID_ID3D12_OBJECT: GUID = GUID::from_u128(0xc4fec28f_7966_4e95_9f94_f431cb56c3b8);

/// `{905db94b-a00c-4140-9df5-2b64ca9ea357}`
pub const IID_ID3D12_DEVICE_CHILD: GUID = GUID::from_u128(0x905db94b_a00c_4140_9df5_2b64ca9ea357);

/// `{63ee58fb-1268-4835-86da-f008ce62f0d6}`
pub const IID_ID3D12_PAGEABLE: GUID = GUID::from_u128(0x63ee58fb_1268_4835_86da_f008ce62f0d6);

/// `{189819f1-1db6-4b57-be54-1821339b85f7}`
pub const IID_ID3D12_DEVICE: GUID = GUID::from_u128(0x189819f1_1db6_4b57_be54_1821339b85f7);

/// `{77acce80-638e-4e65-8895-c1f23386863e}`
pub const IID_ID3D12_DEVICE1: GUID = GUID::from_u128(0x77acce80_638e_4e65_8895_c1f23386863e);

/// `{30baa41e-b15b-475c-a0bb-1af5c5b64328}`
pub const IID_ID3D12_DEVICE2: GUID = GUID::from_u128(0x30baa41e_b15b_475c_a0bb_1af5c5b64328);

/// `{e865df17-a9ee-46f9-a463-3098315aa2e5}`
pub const IID_ID3D12_DEVICE4: GUID = GUID::from_u128(0xe865df17_a9ee_46f9_a463_3098315aa2e5);

/// `{81dadc15-2bad-4392-93c5-101345c4aa98}`
pub const IID_ID3D12_DEVICE3: GUID = GUID::from_u128(0x81dadc15_2bad_4392_93c5_101345c4aa98);

/// `{8b4f173b-2fea-4b80-8f58-4307191ab95d}`
pub const IID_ID3D12_DEVICE5: GUID = GUID::from_u128(0x8b4f173b_2fea_4b80_8f58_4307191ab95d);

/// `{c70b221b-40e4-4a17-89af-025a0727a6dc}`
pub const IID_ID3D12_DEVICE6: GUID = GUID::from_u128(0xc70b221b_40e4_4a17_89af_025a0727a6dc);

/// `{9218e6bb-f944-4f7e-a75c-b1b2c7b701f3}`
pub const IID_ID3D12_DEVICE8: GUID = GUID::from_u128(0x9218e6bb_f944_4f7e_a75c_b1b2c7b701f3);

/// `{4c80e962-f032-4f60-bc9e-ebc2cfa1d83c}`
pub const IID_ID3D12_DEVICE9: GUID = GUID::from_u128(0x4c80e962_f032_4f60_bc9e_ebc2cfa1d83c);

/// `{517f8718-aa66-49f9-b02b-a7ab89c06031}`
pub const IID_ID3D12_DEVICE10: GUID = GUID::from_u128(0x517f8718_aa66_49f9_b02b_a7ab89c06031);

/// `{5405c344-d457-444e-b4dd-2366e45aee39}`
pub const IID_ID3D12_DEVICE11: GUID = GUID::from_u128(0x5405c344_d457_444e_b4dd_2366e45aee39);

/// `{5af5c532-4c91-4cd0-b541-15a405395fc5}`
pub const IID_ID3D12_DEVICE12: GUID = GUID::from_u128(0x5af5c532_4c91_4cd0_b541_15a405395fc5);

/// `{14eecffc-4df8-40f7-a118-5c816f45695e}`
pub const IID_ID3D12_DEVICE13: GUID = GUID::from_u128(0x14eecffc_4df8_40f7_a118_5c816f45695e);

/// `{5f6e592d-d895-44c2-8e4a-88ad4926d323}`
pub const IID_ID3D12_DEVICE14: GUID = GUID::from_u128(0x5f6e592d_d895_44c2_8e4a_88ad4926d323);

/// `{76cff76f-1e9b-4450-8cdc-34f1af788e5b}`
pub const IID_ID3D12_DEVICE15: GUID = GUID::from_u128(0x76cff76f_1e9b_4450_8cdc_34f1af788e5b);

/// `{b34a50dd-e102-428f-82a0-82294a27bbe6}`
pub const IID_ID3D12_DEVICE16: GUID = GUID::from_u128(0xb34a50dd_e102_428f_82a0_82294a27bbe6);

/// `{42f64b44-6264-4a04-b644-34ff8d280c1a}`
pub const IID_ID3D12_DEVICE17: GUID = GUID::from_u128(0x42f64b44_6264_4a04_b644_34ff8d280c1a);

/// `{c54a6b66-72df-4ee8-8be5-a946a1429214}`
pub const IID_ID3D12_ROOT_SIGNATURE: GUID =
    GUID::from_u128(0xc54a6b66_72df_4ee8_8be5_a946a1429214);

/// `{765a30f3-f624-4c6f-a828-ace948622445}`
pub const IID_ID3D12_PIPELINE_STATE: GUID =
    GUID::from_u128(0x765a30f3_f624_4c6f_a828_ace948622445);

/// `{7116d91c-e7e4-47ce-b8c6-ec8168f437e5}`
pub const IID_ID3D12_COMMAND_LIST: GUID = GUID::from_u128(0x7116d91c_e7e4_47ce_b8c6_ec8168f437e5);

/// `{5b160d0f-ac1b-4185-8ba8-b3ae42a5a455}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST: GUID =
    GUID::from_u128(0x5b160d0f_ac1b_4185_8ba8_b3ae42a5a455);

/// `{6102dee4-af59-4b09-b999-b44d73f09b24}`
pub const IID_ID3D12_COMMAND_ALLOCATOR: GUID =
    GUID::from_u128(0x6102dee4_af59_4b09_b999_b44d73f09b24);

/// `{553103fb-1fe7-4557-bb38-946d7d0e7ca7}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST1: GUID =
    GUID::from_u128(0x553103fb_1fe7_4557_bb38_946d7d0e7ca7);

/// `{38c3e585-ff17-412c-9150-4fc6f9d72a28}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST2: GUID =
    GUID::from_u128(0x38c3e585_ff17_412c_9150_4fc6f9d72a28);

/// `{6fda83a7-b84c-4e38-9ac8-c7bd22016b3d}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST3: GUID =
    GUID::from_u128(0x6fda83a7_b84c_4e38_9ac8_c7bd22016b3d);

/// `{8754318e-d3a9-4541-98cf-645b50dc4874}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST4: GUID =
    GUID::from_u128(0x8754318e_d3a9_4541_98cf_645b50dc4874);

/// `{55050859-4024-474c-87f5-6472eaee44ea}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST5: GUID =
    GUID::from_u128(0x55050859_4024_474c_87f5_6472eaee44ea);

/// `{c3827890-e548-4cfa-96cf-5689a9370f80}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST6: GUID =
    GUID::from_u128(0xc3827890_e548_4cfa_96cf_5689a9370f80);

/// `{dd171223-8b61-4769-90e3-160ccde4e2c1}` (`ID3D12GraphicsCommandList7`, Enhanced Barriers)
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST7: GUID =
    GUID::from_u128(0xdd171223_8b61_4769_90e3_160ccde4e2c1);

/// `{ee936ef9-599d-4d28-938e-23c4ad05ce51}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST8: GUID =
    GUID::from_u128(0xee936ef9_599d_4d28_938e_23c4ad05ce51);

/// `{34ed2808-ffe6-4c2b-b11a-cabd2b0c59e1}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST9: GUID =
    GUID::from_u128(0x34ed2808_ffe6_4c2b_b11a_cabd2b0c59e1);

/// `{7013c015-d161-4b63-a08c-238552dd8acc}`
pub const IID_ID3D12_GRAPHICS_COMMAND_LIST10: GUID =
    GUID::from_u128(0x7013c015_d161_4b63_a08c_238552dd8acc);

/// `{0ec870a6-5d7e-4c22-8cfc-5baae07616ed}`
pub const IID_ID3D12_COMMAND_QUEUE: GUID = GUID::from_u128(0x0ec870a6_5d7e_4c22_8cfc_5baae07616ed);

/// `{c64226a8-9201-46af-b4cc-53fb9ff7414f}`
pub const IID_ID3D12_PIPELINE_LIBRARY: GUID =
    GUID::from_u128(0xc64226a8_9201_46af_b4cc_53fb9ff7414f);

/// `{80eabf42-2568-4e5e-bd82-c37f86961dc3}`
pub const IID_ID3D12_PIPELINE_LIBRARY1: GUID =
    GUID::from_u128(0x80eabf42_2568_4e5e_bd82_c37f86961dc3);

/// `{696442be-a72e-4059-bc79-5b5c98040fad}`
pub const IID_ID3D12_RESOURCE: GUID = GUID::from_u128(0x696442be_a72e_4059_bc79_5b5c98040fad);

/// `{6b3b2502-6e51-45b3-90ee-9884265e8df3}`
pub const IID_ID3D12_HEAP: GUID = GUID::from_u128(0x6b3b2502_6e51_45b3_90ee_9884265e8df3);

/// `{8efb471d-616c-4f49-90f7-127bb763fa51}`
pub const IID_ID3D12_DESCRIPTOR_HEAP: GUID =
    GUID::from_u128(0x8efb471d_616c_4f49_90f7_127bb763fa51);

/// `{c36a797c-ec80-4f0a-8985-a7b2475082d1}`
pub const IID_ID3D12_COMMAND_SIGNATURE: GUID =
    GUID::from_u128(0xc36a797c_ec80_4f0a_8985_a7b2475082d1);

/// `{5c014b53-68a1-4b9b-8bd1-dd6046b9358b}`
pub const IID_ID3D12_DEVICE7: GUID = GUID::from_u128(0x5c014b53_68a1_4b9b_8bd1_dd6046b9358b);

/// `{7f91ce67-090c-4bb7-b78e-ed8ff2e31da0}`
pub const IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER: GUID =
    GUID::from_u128(0x7f91ce67_090c_4bb7_b78e_ed8ff2e31da0);

/// `{344488b7-6846-474b-b989-f027448245e0}` (`ID3D12Debug`, `d3d12sdklayers.h`)
pub const IID_ID3D12_DEBUG: GUID = GUID::from_u128(0x344488b7_6846_474b_b989_f027448245e0);

/// `{0742a90b-c387-483f-b946-30a7e4e61458}` (`ID3D12InfoQueue`)
pub const IID_ID3D12_INFO_QUEUE: GUID =
    GUID::from_u128(0x0742a90b_c387_483f_b946_30a7e4e61458);

/// `{0a753dcf-c4d8-4b91-adf6-be5a60d95a76}`
pub const IID_ID3D12_FENCE: GUID = GUID::from_u128(0x0a753dcf_c4d8_4b91_adf6_be5a60d95a76);

/// `{0d9658ae-ed45-469e-a61d-970ec583cab4}`
pub const IID_ID3D12_QUERY_HEAP: GUID = GUID::from_u128(0x0d9658ae_ed45_469e_a61d_970ec583cab4);

/// `{61f307d3-d34e-4e7c-8374-3ba4de23cccb}`
pub const IID_ID3D12_DEVICE_FACTORY: GUID =
    GUID::from_u128(0x61f307d3_d34e_4e7c_8374_3ba4de23cccb);

/// `{e9eb5314-33aa-42b2-a718-d77f58b1f1c7}`
pub const IID_ID3D12_SDK_CONFIGURATION: GUID =
    GUID::from_u128(0xe9eb5314_33aa_42b2_a718_d77f58b1f1c7);

/// `{8aaf9303-ad25-48b9-9a57-d9c37e009d9f}`
pub const IID_ID3D12_SDK_CONFIGURATION1: GUID =
    GUID::from_u128(0x8aaf9303_ad25_48b9_9a57_d9c37e009d9f);

// ---------------------------------------------------------------------------
// DXGI COM IIDs (verified against Windows SDK 10.0.26100.0 dxgi*.h)
// ---------------------------------------------------------------------------

/// `{aec22fb8-76f3-4639-9be0-28eb43a67a2e}`
pub const IID_IDXGI_OBJECT: GUID = GUID::from_u128(0xaec22fb8_76f3_4639_9be0_28eb43a67a2e);

/// `{2411e7e1-12ac-4ccf-bd14-9798e8534dc0}`
pub const IID_IDXGI_ADAPTER: GUID = GUID::from_u128(0x2411e7e1_12ac_4ccf_bd14_9798e8534dc0);

/// `{29038f61-3839-4626-91fd-086879011a05}`
pub const IID_IDXGI_ADAPTER1: GUID = GUID::from_u128(0x29038f61_3839_4626_91fd_086879011a05);

/// `{7b7166ec-21c7-44ae-b21a-c9ae321ae369}`
pub const IID_IDXGI_FACTORY: GUID = GUID::from_u128(0x7b7166ec_21c7_44ae_b21a_c9ae321ae369);

/// `{770aae78-f26f-4dba-a829-253c83d1b387}`
pub const IID_IDXGI_FACTORY1: GUID = GUID::from_u128(0x770aae78_f26f_4dba_a829_253c83d1b387);

/// `{50c83a1c-e072-4c48-87b0-3630fa36a6d0}`
pub const IID_IDXGI_FACTORY2: GUID = GUID::from_u128(0x50c83a1c_e072_4c48_87b0_3630fa36a6d0);

/// `{25483823-cd46-4c7d-86ca-47aa95b837bd}`
pub const IID_IDXGI_FACTORY3: GUID = GUID::from_u128(0x25483823_cd46_4c7d_86ca_47aa95b837bd);

/// `{1bc6ea02-ef36-464f-bf0c-21ca39e5168a}`
pub const IID_IDXGI_FACTORY4: GUID = GUID::from_u128(0x1bc6ea02_ef36_464f_bf0c_21ca39e5168a);

/// `{310d36a0-d2e7-4c0a-aa04-6a9d23b8886a}` (`IDXGISwapChain`)
pub const IID_IDXGI_SWAP_CHAIN: GUID =
    GUID::from_u128(0x310d36a0_d2e7_4c0a_aa04_6a9d23b8886a);

/// `{790a45f7-0d42-4876-983a-0a55cfe6f4aa}` (`IDXGISwapChain1`)
pub const IID_IDXGI_SWAP_CHAIN1: GUID =
    GUID::from_u128(0x790a45f7_0d42_4876_983a_0a55cfe6f4aa);

/// `{114863bf-c386-4aee-b39d-8f0bbb062955}`
pub const CLSID_D3D12_DEVICE_FACTORY: GUID =
    GUID::from_u128(0x114863bf_c386_4aee_b39d_8f0bbb062955);

/// `{7cda6aca-a03e-49c8-9458-0334d20e07ce}`
pub const CLSID_D3D12_SDK_CONFIGURATION: GUID =
    GUID::from_u128(0x7cda6aca_a03e_49c8_9458_0334d20e07ce);

/// `{8ba5fb08-5195-40e2-ac58-0d989c3a0102}` (`ID3D10Blob` / `ID3DBlob`)
pub const IID_ID3D_BLOB: GUID = GUID::from_u128(0x8ba5fb08_5195_40e2_ac58_0d989c3a0102);

/// `{db6f6ddb-ac77-4e88-8253-819df9bbf140}` (used by `IDXGIAdapter1::CheckInterfaceSupport`)
pub const IID_ID3D11_DEVICE: GUID = GUID::from_u128(0xdb6f6ddb_ac77_4e88_8253_819df9bbf140);

/// `{9b7e4c0f-342c-4106-a19f-4f2704f689f0}` (fallback for `CheckInterfaceSupport`)
pub const IID_ID3D10_DEVICE: GUID = GUID::from_u128(0x9b7e4c0f_342c_4106_a19f_4f2704f689f0);

// ---------------------------------------------------------------------------
// DXC COM CLSIDs & IIDs (verified against Windows SDK 10.0.26100.0 dxcapi.h)
// ---------------------------------------------------------------------------

/// `{73e22d93-e6ce-47f3-b5bf-f0664f39c1b0}`
pub const CLSID_DXC_COMPILER: GUID = GUID::from_u128(0x73e22d93_e6ce_47f3_b5bf_f0664f39c1b0);

/// `{6245d6af-66e0-48fd-80b4-4d271796748c}` (`CLSID_DxcUtils` alias)
pub const CLSID_DXC_LIBRARY: GUID = GUID::from_u128(0x6245d6af_66e0_48fd_80b4_4d271796748c);

/// `{8ca3e215-f728-4cf3-8cdd-88af917587a1}`
pub const CLSID_DXC_VALIDATOR: GUID = GUID::from_u128(0x8ca3e215_f728_4cf3_8cdd_88af917587a1);

/// `{d728db68-f903-4f80-94cd-dccf76ec7151}`
pub const CLSID_DXC_ASSEMBLER: GUID = GUID::from_u128(0xd728db68_f903_4f80_94cd_dccf76ec7151);

/// `{8ba5fb08-5195-40e2-ac58-0d989c3a0102}`
pub const IID_IDXC_BLOB: GUID = GUID::from_u128(0x8ba5fb08_5195_40e2_ac58_0d989c3a0102);

/// `{7241d424-2646-4191-97c0-98e96e42fc68}`
pub const IID_IDXC_BLOB_ENCODING: GUID = GUID::from_u128(0x7241d424_2646_4191_97c0_98e96e42fc68);

/// `{e5204dc7-d18c-4c3c-bdfb-851673980fe7}`
pub const IID_IDXC_LIBRARY: GUID = GUID::from_u128(0xe5204dc7_d18c_4c3c_bdfb_851673980fe7);

/// `{cedb484a-d4e9-445a-b991-ca21ca157dc2}`
pub const IID_IDXC_OPERATION_RESULT: GUID =
    GUID::from_u128(0xcedb484a_d4e9_445a_b991_ca21ca157dc2);

/// `{58346cda-dde7-4497-9461-6f87af5e0659}`
pub const IID_IDXC_RESULT: GUID = GUID::from_u128(0x58346cda_dde7_4497_9461_6f87af5e0659);

/// `{228b4687-5a6a-4730-900c-9702b2203f54}`
pub const IID_IDXC_COMPILER3: GUID = GUID::from_u128(0x228b4687_5a6a_4730_900c_9702b2203f54);

/// `{a6e82bd2-1fd7-4826-9811-2857e797f49a}`
pub const IID_IDXC_VALIDATOR: GUID = GUID::from_u128(0xa6e82bd2_1fd7_4826_9811_2857e797f49a);

/// `{091f7a26-1c1f-4948-904b-e6e3a8a771d5}`
pub const IID_IDXC_ASSEMBLER: GUID = GUID::from_u128(0x091f7a26_1c1f_4948_904b_e6e3a8a771d5);

/// Compares two COM GUIDs by exact ABI field equality.
#[inline]
pub const fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1
        && a.data2 == b.data2
        && a.data3 == b.data3
        && a.data4[0] == b.data4[0]
        && a.data4[1] == b.data4[1]
        && a.data4[2] == b.data4[2]
        && a.data4[3] == b.data4[3]
        && a.data4[4] == b.data4[4]
        && a.data4[5] == b.data4[5]
        && a.data4[6] == b.data4[6]
        && a.data4[7] == b.data4[7]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_guids_match_sdk_fields() {
        assert_eq!(IID_ID3D12_DEVICE.data1, 0x1898_19f1);
        assert_eq!(IID_ID3D12_DEVICE1.data1, 0x77ac_ce80);
        assert_eq!(IID_ID3D12_DEVICE2.data1, 0x30ba_a41e);
        assert_eq!(IID_ID3D12_DEVICE3.data1, 0x81da_dc15);
        assert_eq!(IID_ID3D12_DEVICE5.data1, 0x8b4f_173b);
        assert_eq!(IID_ID3D12_DEVICE6.data1, 0xc70b_221b);
        assert_eq!(IID_ID3D12_DEVICE7.data1, 0x5c01_4b53);
        assert_eq!(IID_ID3D12_DEVICE8.data1, 0x9218_e6bb);
        assert_eq!(IID_ID3D12_DEVICE9.data1, 0x4c80_e962);
        assert_eq!(IID_ID3D12_HEAP.data1, 0x6b3b_2502);
        assert_eq!(IID_ID3D12_DESCRIPTOR_HEAP.data1, 0x8efb_471d);
        assert_eq!(IID_ID3D12_COMMAND_SIGNATURE.data1, 0xc36a_797c);
        assert_eq!(
            IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER.data1,
            0x7f91_ce67
        );
        assert_eq!(IID_ID3D12_ROOT_SIGNATURE.data1, 0xc54a_6b66);
        assert_eq!(IID_ID3D12_PIPELINE_STATE.data1, 0x765a_30f3);
        assert_eq!(IID_ID3D12_SDK_CONFIGURATION.data1, 0xe9eb_5314);
        assert_eq!(IID_IDXGI_OBJECT.data1, 0xaec2_2fb8);
        assert_eq!(IID_IDXGI_ADAPTER.data1, 0x2411_e7e1);
        assert_eq!(IID_IDXGI_ADAPTER1.data1, 0x2903_8f61);
        assert_eq!(IID_IDXGI_FACTORY.data1, 0x7b71_66ec);
        assert_eq!(IID_IDXGI_FACTORY1.data1, 0x770a_ae78);
        assert_eq!(IID_IDXGI_FACTORY2.data1, 0x50c8_3a1c);
        assert_eq!(IID_IDXGI_FACTORY3.data1, 0x2548_3823);
        assert_eq!(IID_IDXGI_FACTORY4.data1, 0x1bc6_ea02);
        assert_eq!(IID_ID3D12_GRAPHICS_COMMAND_LIST6.data1, 0xc382_7890);
        assert_eq!(IID_ID3D12_GRAPHICS_COMMAND_LIST7.data1, 0xdd17_1223);
        assert_eq!(IID_ID3D12_GRAPHICS_COMMAND_LIST8.data1, 0xee93_6ef9);
        assert_eq!(IID_ID3D12_GRAPHICS_COMMAND_LIST9.data1, 0x34ed_2808);
        assert_eq!(IID_ID3D12_GRAPHICS_COMMAND_LIST10.data1, 0x7013_c015);
        assert_eq!(IID_ID3D12_DEVICE10.data1, 0x517f_8718);
        assert_eq!(IID_ID3D12_DEVICE14.data1, 0x5f6e_592d);
        assert_eq!(IID_ID3D12_DEVICE15.data1, 0x76cf_f76f);
        assert_eq!(IID_ID3D12_DEVICE16.data1, 0xb34a_50dd);
        assert_eq!(IID_ID3D12_DEVICE17.data1, 0x42f6_4b44);
        assert_eq!(IID_ID3D12_COMMAND_ALLOCATOR.data1, 0x6102_dee4);
        assert_eq!(IID_ID3D12_DEBUG.data1, 0x3444_88b7);
        assert_eq!(IID_ID3D12_INFO_QUEUE.data1, 0x0742_a90b);
        assert_eq!(IID_IDXGI_SWAP_CHAIN1.data1, 0x790a_45f7);
        assert_eq!(IID_ID3D12_PIPELINE_LIBRARY.data1, 0xc642_26a8);
        assert_eq!(IID_ID3D12_PIPELINE_LIBRARY1.data1, 0x80ea_bf42);
        assert_eq!(CLSID_D3D12_DEVICE_FACTORY.data1, 0x1148_63bf);
        assert_eq!(CLSID_D3D12_SDK_CONFIGURATION.data1, 0x7cda_6aca);
        assert_eq!(
            IID_ID3D11_DEVICE.data4,
            [0x82, 0x53, 0x81, 0x9d, 0xf9, 0xbb, 0xf1, 0x40]
        );
        assert_eq!(
            IID_ID3D10_DEVICE.data4,
            [0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0]
        );
        assert!(guid_eq(&IID_ID3D12_DEVICE, &IID_ID3D12_DEVICE));
        assert!(!guid_eq(&IID_ID3D12_DEVICE, &IID_ID3D12_DEVICE1));
    }
}

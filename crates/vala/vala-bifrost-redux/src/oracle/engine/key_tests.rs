use super::*;
use crate::oracle::engine::t1::{BlockSink, T1, T1Plan};
use crate::oracle::engine::{RecordDesc, SlotKind};
use crate::oracle::fused::test_support::count_thread_allocations;

/// Independently pinned SipHash-2-4-128 vectors for key `00..0f`.
const SIP128_REQUIRED_VECTORS: [(usize, u64, u64); 262] = [
    (0, 0xe6a8_25ba_047f_81a3, 0x9302_55c7_1472_f66d),
    (1, 0x44af_996b_d8c1_87da, 0x45fc_229b_1159_7634),
    (2, 0xc75d_a4a4_8d22_7781, 0xe4ff_0af6_de8b_a3fc),
    (3, 0x4ea9_6752_0cb6_709c, 0x51ed_8529_b0b6_335f),
    (4, 0xaf8f_9c2d_c164_81f8, 0x7955_cd7b_7c6e_0f7d),
    (5, 0x886f_7780_5987_6813, 0x2796_0e69_077a_5254),
    (6, 0x1386_208b_33ca_ee14, 0x5ea1_d78f_30a0_5e48),
    (7, 0x53c1_dbd8_beeb_f1a1, 0x3982_f01f_a64a_b8c0),
    (8, 0x61f5_5862_baa9_623b, 0xb497_14f3_64e2_830f),
    (9, 0xabba_d90a_0699_4426, 0xed71_6dbb_028b_7fc4),
    (10, 0x5669_1478_c30d_1100, 0xbafb_d0f3_d347_54c9),
    (11, 0x7766_6b38_68c5_5101, 0x18dc_e581_6fdc_b4a2),
    (12, 0x58f3_5e90_66b2_26d6, 0x25c1_3285_f64d_6382),
    (13, 0x108b_c0e9_47e2_6998, 0xf752_b9c4_4f93_29d0),
    (14, 0x9cde_d766_acef_fc31, 0x0249_49e4_5f48_c77e),
    (15, 0x11a8_b033_99e9_9354, 0xd9c3_cf97_0fec_087e),
    (16, 0xbb54_b067_caa4_e26e, 0x7705_2385_bf15_33fd),
    (17, 0x98b8_8d73_e806_3d47, 0x4077_e47a_c466_c054),
    (18, 0x8548_bf23_e4e5_26a4, 0x23f7_aefe_81a4_4d29),
    (19, 0xb0fa_65cf_3177_0178, 0xb12e_5152_8920_d574),
    (20, 0x7390_223f_83fc_259e, 0xeb39_38e8_a544_933e),
    (21, 0x215a_52be_5a49_8e56, 0x121d_073e_cd14_228a),
    (22, 0x9a6b_d152_45b5_294a, 0xae0a_ff8e_5210_9c46),
    (23, 0xe0f5_a9d5_dd84_d1c9, 0x1c69_bf9a_9ae2_8ccf),
    (24, 0xd850_bd78_ae79_b42d, 0xad32_618a_178a_2a88),
    (25, 0x7b44_5e2d_045f_ce8e, 0x6f8f_8dcb_eab9_5150),
    (26, 0xe807_c3b3_b453_0b9c, 0x661f_1478_86e0_ae7e),
    (27, 0xe4ea_a669_af48_f2ab, 0x94eb_9e12_2feb_d3bf),
    (28, 0x884b_5768_16da_6406, 0xf4ae_5873_02f3_35b9),
    (29, 0xe97d_33bf_c49d_4baa, 0xb76a_7c46_3cfd_d40c),
    (30, 0xde6b_af1f_477f_5cea, 0x8722_6d68_d4d7_1a2b),
    (31, 0xfcfa_2332_18b0_3929, 0x353d_c452_4fde_2317),
    (32, 0x3efc_ea5e_ca56_397c, 0x68eb_4665_559d_3e36),
    (33, 0x321c_f046_7107_c677, 0xcfff_a94e_5f9d_b6b6),
    (34, 0xdf7e_84b8_6c98_a637, 0xde54_9b30_f1f0_2509),
    (35, 0xf9a8_a99d_e6f0_05a7, 0xc88c_3c92_2e1a_2407),
    (36, 0x4648_c429_1f7d_c43d, 0x1167_4f90_ed76_9e1e),
    (37, 0x1a0e_fce6_01bf_620d, 0x2b69_d3c5_5147_3c0d),
    (38, 0x9e66_7cca_8b46_038c, 0xb5e7_be4b_085e_fde4),
    (39, 0x9c2c_af3b_b95b_8a52, 0xd92b_d2d0_e5cc_7344),
    (40, 0xad5d_c995_1e30_6adf, 0xd83b_91c6_c80c_ae97),
    (41, 0x397f_852c_9089_1180, 0xdbb6_705e_2891_35e7),
    (42, 0xbb31_c2c9_6a34_17e6, 0x5b0c_cacc_34ae_5036),
    (43, 0xaa21_b7ef_3734_d927, 0x89df_5aec_dc21_1840),
    (44, 0x785e_9ced_9d7d_2389, 0x4273_cc66_b1c9_b1d8),
    (45, 0x657d_5ebf_9180_6d4a, 0x4cb1_50a2_94fa_8911),
    (46, 0x89ae_e755_60f9_330e, 0x0229_49cf_3d0e_fc3f),
    (47, 0xd119_0b72_2b43_1ce6, 0x1b15_63dc_4bd8_c88e),
    (48, 0xcf82_f749_f5ae_e5f7, 0x169b_2608_a655_9037),
    (49, 0x4fa5_b7d0_0f03_8d43, 0x0364_1a20_adf2_37a8),
    (50, 0xe304_bf4f_eed3_90a5, 0x3f42_86f2_270d_7e24),
    (51, 0xc493_fe72_a1c1_e25f, 0x38f5_f9ae_7cd3_5cb1),
    (52, 0x6eb3_06bd_5c32_972c, 0x7c01_3a8b_d03d_13b2),
    (53, 0x94ca_6b7a_2214_c892, 0x9ed3_2a00_9f65_f09f),
    (54, 0x8c32_d80b_1150_e8dc, 0x871d_91d6_4108_d5fb),
    (55, 0x1279_dac7_8449_f167, 0xda83_2592_b52b_e348),
    (56, 0xe94e_d572_cff2_3819, 0x362a_1da9_6f16_947e),
    (57, 0xfe49_ed46_961e_4874, 0x8e69_0416_3024_620f),
    (58, 0xd8d6_a998_dea5_fc57, 0x1d8a_3d58_d038_6400),
    (59, 0xbe1c_dcef_1cde_ec9f, 0x5953_57d9_7436_76d4),
    (60, 0x53f1_28eb_000c_04e3, 0x40e7_72d8_cb73_ca66),
    (61, 0xfe1d_836a_9a00_9776, 0x7a0f_6793_591c_a9cc),
    (62, 0xa067_f521_2354_5358, 0xbd59_47f0_a447_d505),
    (63, 0x4a83_502f_77d1_5051, 0x7cbd_3f97_9a06_3e50),
    (64, 0x3fcd_d4c0_7d07_af1e, 0x4ba7_5836_384d_ad8c),
    (65, 0xc8e1_91fe_983e_2302, 0xef61_5228_0dca_0d22),
    (66, 0xd6d7_0586_7c45_0a0d, 0xd6b2_3c54_d5ab_d38e),
    (67, 0xc779_d02c_9b57_051b, 0x6e2d_c1dd_aade_5f06),
    (68, 0x76b1_225d_f1f5_7c2e, 0x20c4_ec55_3c6c_c5b7),
    (69, 0xc2a7_a221_3243_a085, 0x42d0_cebc_1385_2874),
    (70, 0x4384_52e1_58e3_36ab, 0xfd02_7fc3_e9fc_b469),
    (71, 0x8d84_b6a6_1646_3ab8, 0x7032_4e2f_581b_e40c),
    (72, 0x06f5_c6fc_509f_3539, 0xa27e_827f_04c9_0825),
    (73, 0x691c_61f7_8dab_cc30, 0x4375_96e0_cb30_7744),
    (74, 0xb8ab_fe83_aee9_b1a6, 0x6b1c_f612_ad49_3c97),
    (75, 0x2e2b_ee87_fe4a_b14f, 0x5e02_0bb4_f4db_f822),
    (76, 0xdd3d_d6d1_039f_6a8c, 0xe88f_645a_9cf7_1763),
    (77, 0x0cd8_b8e7_e3ef_aa3d, 0x5a4e_6f33_5979_7dfa),
    (78, 0x8683_bae9_9b0a_e023, 0x174d_69a8_aa00_2313),
    (79, 0x11bd_255c_d6b1_4e02, 0x4e01_b516_da99_57c6),
    (80, 0xf870_437a_e16a_c7d2, 0x22f8_0d5a_79a4_fb58),
    (81, 0x50ed_451e_e3cc_7dab, 0xc8b1_4061_8612_e63f),
    (82, 0x90b7_f3f8_32ae_09a7, 0x7dbd_f274_7bc0_7785),
    (83, 0x77d9_5ed7_11e3_998f, 0x2896_e6e7_e6ac_7b33),
    (84, 0x9077_bb00_bf0e_6dd1, 0x6569_0724_5101_717c),
    (85, 0x2210_59ba_0e14_38e1, 0x199b_df93_22d3_b1c0),
    (86, 0x54cd_bc13_67b8_5957, 0x4bc8_f882_c368_99cf),
    (87, 0xf5c8_eafc_fd73_780c, 0x009e_668a_0cf7_6728),
    (88, 0x5b5b_6e8a_6fec_fa84, 0xe916_6a0f_98ff_4c0d),
    (89, 0x0971_8875_6897_44c4, 0x4dc4_08dc_a9bb_f18b),
    (90, 0xdac3_531b_16ae_74b4, 0x6721_13c3_e0ef_9589),
    (91, 0x2042_795c_bf36_f2e1, 0xda92_86a3_0ee5_7b0a),
    (92, 0x0501_b777_b2a2_b05f, 0x34b9_c929_15f0_80cb),
    (93, 0x2594_5d3d_3bbd_e1a5, 0x6002_3eed_19ad_4555),
    (94, 0x272d_11d4_3e5c_047e, 0x4344_0b46_7a78_0cc7),
    (95, 0x2fed_cf1a_628f_8f40, 0x1d07_95fb_c6c3_e602),
    (96, 0x42d4_7346_4431_97e7, 0xca68_27da_64d7_1001),
    (97, 0xbcc2_cc8d_f5c2_0c8e, 0xf4d9_1520_03fe_3b76),
    (98, 0x211e_2364_fa15_1afc, 0xfc9c_5000_6e03_7faa),
    (99, 0x064c_c6bd_786b_9053, 0x511a_fd1f_7a15_0d5b),
    (100, 0x3317_be09_d02d_7339, 0xd9e6_e58f_35c6_9782),
    (101, 0xd7c8_f15b_a391_7f23, 0xcfe5_8a4c_7c4f_404c),
    (102, 0x2dc0_46a9_5a6d_cd54, 0x071d_32eb_e0cc_56d1),
    (103, 0xab96_3e0e_d07c_fc1f, 0x2d70_4006_f28c_869e),
    (104, 0xb18d_74d5_3042_2109, 0x4ec4_6bcc_29f0_a3f1),
    (105, 0x1287_2162_7037_19b4, 0xd867_e064_3197_f9c7),
    (106, 0xe829_528e_41b0_132b, 0x8cd2_de66_8c4e_307c),
    (107, 0xb6b2_b3ea_3441_021f, 0xaf57_4316_8031_b9f3),
    (108, 0x601e_a846_1550_a432, 0x24e1_3433_99c7_5332),
    (109, 0x5373_4f99_fbd6_18e8, 0x2230_e9b6_cf9e_79bb),
    (110, 0xd8ff_6c20_2199_816b, 0x9113_82e8_31e4_1adf),
    (111, 0xcba0_173c_3e72_5b95, 0x36cc_710b_3c36_fe00),
    (112, 0xb0df_bda1_24a7_abac, 0xee4f_37b6_ed56_d826),
    (113, 0x205d_12c4_a057_a361, 0x6efe_4dbc_4dd3_e5e1),
    (114, 0x4982_0655_1eb7_5905, 0x244e_5d89_8693_1442),
    (115, 0x30bf_5ce6_448b_b7c9, 0x7676_37c4_f0a8_a714),
    (116, 0x0c00_04e1_ac2d_b06c, 0xacc8_4275_053a_ed5e),
    (117, 0x5b7d_6c8d_7268_996a, 0x77d0_a6c4_e1ed_47e8),
    (118, 0xd5f8_3734_b3f3_17db, 0x7437_5fc4_f3ac_1443),
    (119, 0xb883_4e10_26df_c90f, 0xe7c9_de03_0014_a330),
    (120, 0x8545_4c34_72ad_1d4a, 0xd90c_8816_522d_c518),
    (121, 0xbc0b_60a6_9101_ce0c, 0x3771_10bf_193e_f5d1),
    (122, 0x3866_ade7_e09a_b447, 0x9842_a6ca_30d8_061b),
    (123, 0x93b0_9aa3_cbfb_dc49, 0x6757_8350_1be1_b2ff),
    (124, 0xbf1e_e3c9_27e8_e7b6, 0x273a_b9a8_8029_1ee8),
    (125, 0x22fe_35fb_7516_8014, 0x818e_8a47_2655_6a5a),
    (126, 0xac66_c389_ef45_b8cb, 0xbf5a_4f15_6e91_b591),
    (127, 0x88d4_4087_d7f8_016b, 0x3dc2_873e_fe3a_3342),
    (128, 0x3d08_5502_39bd_b4d1, 0x66f0_7a6e_3d48_beda),
    (129, 0x9772_2105_0c50_5661, 0x4e42_6e57_0c05_3b03),
    (130, 0xac49_1e87_5455_103d, 0xa1c3_6a05_d900_9f2e),
    (131, 0x5311_8dd1_55c8_9871, 0xba49_4ddf_75dc_2218),
    (132, 0xf6f6_b699_e449_befe, 0x7f68_ab84_cf01_5616),
    (133, 0x2985_924e_5114_91b9, 0xfb5b_520d_5207_45f7),
    (134, 0xfe49_fbe8_999e_1e38, 0x9c8d_48ea_a4f5_0e18),
    (135, 0x3988_eda1_5e32_1c53, 0x23fb_31f3_01b1_9038),
    (136, 0x56b0_d004_b6a8_917f, 0xc04c_895b_dda5_896e),
    (137, 0xad08_707a_ab43_0686, 0x8b3c_2ece_83a5_3def),
    (138, 0x4fb2_7764_dce0_573b, 0xb1a7_3633_d1ee_3d7f),
    (139, 0x9557_03b3_25a4_d09d, 0x49d1_c266_9069_fd9e),
    (140, 0x9c5b_ba1f_4c25_a69a, 0xfefe_7e45_0ab2_8d1e),
    (141, 0xd99b_a7c7_52de_6170, 0x98f8_2417_b58a_a5a9),
    (142, 0x0028_d0d0_0990_61d5, 0x8c58_a9ee_30a7_6d06),
    (143, 0x2e33_4769_02d2_ddbc, 0x3e04_240c_cbaf_d8b8),
    (144, 0x2f85_523a_cbdf_6761, 0x5afe_5254_c668_f177),
    (145, 0xca32_6c3e_5259_bfbd, 0x8528_8431_c2f1_4a14),
    (146, 0x0558_032f_83d8_d20b, 0x235f_2de4_97d3_4cf9),
    (147, 0x950a_2125_ed99_46c4, 0xe95c_1b83_34f3_fc0f),
    (148, 0xcce5_1b38_244f_6bf9, 0x4a06_fff2_4616_111e),
    (149, 0x9555_822f_c223_6ef0, 0x9e93_c368_907b_076d),
    (150, 0x5461_4be4_e656_d1f6, 0x62bd_72e7_219f_775e),
    (151, 0x60ad_07f6_1be5_ad3d, 0x126f_6124_34fd_2150),
    (152, 0xa419_e573_1ff7_4056, 0x1114_7264_fbc1_b735),
    (153, 0xd8e4_1d70_33bd_4e97, 0x58e1_27d0_0e9a_cad8),
    (154, 0x8b12_0c6d_a2c8_d18b, 0x7ef4_3e74_998e_dfd8),
    (155, 0x88c0_254b_9e98_3c6f, 0x5dd9_3bc6_3e96_76e2),
    (156, 0x2f96_b32d_dc80_19b6, 0xa563_4759_646a_0502),
    (157, 0xef8b_f951_b909_eee3, 0x4113_ea72_7dda_e1e1),
    (158, 0x8641_99f9_0dbd_5b92, 0x668a_0be6_86d2_a944),
    (159, 0x4907_1512_5fe3_3fc2, 0xb0e4_21fc_e763_7df6),
    (160, 0x2f78_d389_0329_d65b, 0x56dd_61a9_d6ba_e2de),
    (161, 0x6fd5_9a84_617d_e0ec, 0x729b_9438_0778_e3c7),
    (162, 0xee61_8c35_daf0_364e, 0x18a6_9f62_e619_be94),
    (163, 0x060e_b32f_d2de_72f8, 0x8bc2_9e38_c329_cec5),
    (164, 0xb677_725c_956b_17e8, 0x5bac_3772_80ad_98d1),
    (165, 0x84a4_46c1_69fc_479d, 0x6d46_7a38_b0b6_c5e3),
    (166, 0x5021_8503_8e3e_10a1, 0x3fa5_c60f_56fa_a629),
    (167, 0x0096_d66e_48d6_b495, 0x6f77_2ab3_fb96_830c),
    (168, 0xbfb6_05fd_c619_da57, 0x886b_cff7_cc72_e16c),
    (169, 0x51dc_fe24_00ad_b55a, 0x9f43_fcfc_ab59_c109),
    (170, 0x06ff_a3e0_1517_e72e, 0x91b1_c8b4_8e83_d326),
    (171, 0xc9f6_59fb_653c_3d0d, 0xf648_3596_cba3_c06f),
    (172, 0x7f3d_a383_fdee_4acc, 0x5bf5_ea03_494c_9ab5),
    (173, 0xe077_6e27_990a_2386, 0x9f2c_db3a_574e_dbc4),
    (174, 0xdeda_5870_2a2c_ccf3, 0xd7d1_ef27_e99d_b423),
    (175, 0x2546_c51b_e358_c2e4, 0xe4fc_4613_ee04_855b),
    (176, 0xad14_3773_1e74_d308, 0xb7e0_4a42_5704_cf28),
    (177, 0x9c48_8082_1215_14ae, 0xad95_cb76_1207_0939),
    (178, 0xc9d4_b391_e7d7_593d, 0xb8ce_8d49_44d6_12d8),
    (179, 0x1d31_cf31_5e26_8bba, 0x7697_a0fc_bacb_4334),
    (180, 0xe612_9726_8f9d_ec01, 0x6790_acfe_c386_fc26),
    (181, 0x8c01_ad74_ed83_9c36, 0x7d39_316a_8012_754c),
    (182, 0x0d18_0fa4_5d40_cd25, 0xd28b_5029_dde0_72bc),
    (183, 0xbfa3_86ca_c9ec_8e44, 0xb66f_2fe2_ee24_a59b),
    (184, 0x07b3_e167_5adc_7968, 0x60f5_4d2f_7270_2c5f),
    (185, 0xeaa8_2181_cb9c_7428, 0x27c2_6eea_732b_a15a),
    (186, 0xeedd_837d_6f03_01ca, 0x72a5_c671_93d4_6671),
    (187, 0x8baf_b46c_bda8_aef4, 0xfda8_c67d_b952_5df3),
    (188, 0x92e9_4498_3d0e_782e, 0x9503_5db8_3088_db30),
    (189, 0x2524_e35f_aff4_ad23, 0x857b_a9cc_0e60_7420),
    (190, 0xe3b3_5ba4_cd3d_f1eb, 0x6311_1c21_3dfa_e660),
    (191, 0xf4d1_d5cc_bd26_938f, 0x5f96_c902_1e1f_da8c),
    (192, 0xd174_6504_feda_faf8, 0x1ff3_ac22_7f18_aead),
    (193, 0xceff_97ac_9c1c_426d, 0x956f_ff34_d6ff_ebc5),
    (194, 0xf3e6_4756_a3d5_4ec5, 0xf56c_2b4f_09a6_eb2e),
    (195, 0x5718_621c_bd10_0a3d, 0x62d8_34cb_8486_1415),
    (196, 0x4220_2f65_8991_5c93, 0x1d25_e2eb_5f5e_5239),
    (197, 0xc5f9_84b0_0eda_f505, 0x1bec_82f0_5606_8ce1),
    (198, 0x4cc3_6381_c964_7179, 0xb6fc_bd9a_e99f_b627),
    (199, 0x5fda_4d2b_7bda_5f17, 0x3490_b1be_6cf6_de14),
    (200, 0x9dff_12ed_f453_587c, 0x2d02_4740_bc79_6a83),
    (201, 0xd4e7_d2e5_47a2_1b0a, 0xf834_ecd0_b2c9_a957),
    (202, 0x1d3a_1068_5a16_002c, 0xb0bb_7fc5_7988_cc35),
    (203, 0x2bee_75d9_1d3a_fe0f, 0x084b_5042_3753_e0df),
    (204, 0x5ebe_d392_3f0d_280e, 0xbd41_b69e_c379_08fe),
    (205, 0x57a2_f842_08f8_4a60, 0x1bea_7df6_dd90_3443),
    (206, 0x55e3_bc75_e3a4_7157, 0xf89f_b610_1429_9aeb),
    (207, 0xff32_0aec_3958_403f, 0x5db1_3932_14cb_f965),
    (208, 0x2b33_6f1d_f012_e7f7, 0x3354_7f88_c373_1978),
    (209, 0x23cf_c226_2eb9_2171, 0xa845_6b7f_c1c1_a541),
    (210, 0x8f50_32ed_02c7_a064, 0xf2dc_ef6f_bcf2_8d9a),
    (211, 0x34b1_81bf_f083_d2a3, 0x2eeb_f667_15e2_2f15),
    (212, 0x9720_0467_9c9f_ce10, 0x7562_bef2_9913_ee25),
    (213, 0x6cf0_73f4_bf9a_7359, 0xaf31_9e6b_a1b0_6dcf),
    (214, 0x1c64_3057_f276_7d2c, 0x8774_a53e_afed_75a6),
    (215, 0x68e5_fdad_9d76_4050, 0x481a_4387_98f4_01e2),
    (216, 0x675f_4080_cc20_d2fa, 0x0fd1_1fa1_899a_8dbc),
    (217, 0x50cd_6bb9_7c16_0fb8, 0x5eff_11ee_8941_44d5),
    (218, 0xbd3d_ff59_16c8_7131, 0x31b3_06dd_bbe3_226a),
    (219, 0xca4a_909f_a6ab_48de, 0xc917_d2a4_1af2_2278),
    (220, 0xead0_63ce_428b_cd0e, 0xa11b_d8be_aa2e_02c1),
    (221, 0x55c4_21e1_16f6_a18d, 0x9d37_2962_01e3_baef),
    (222, 0x5649_5279_6722_3e33, 0xa5a8_3fe8_8ad6_fd2e),
    (223, 0xce72_050b_d544_3ba3, 0x8993_aa18_e1e8_dafb),
    (224, 0x786f_85be_094d_45f7, 0x884a_e63c_0cc8_62a3),
    (225, 0x3a7a_109d_db62_0104, 0xd98c_8b2c_3d2a_8b81),
    (226, 0x8470_aa81_1e02_c681, 0xe7cf_c2a0_e7f2_4533),
    (227, 0x6399_59d3_e40e_c97c, 0x2c96_1970_8ba4_fbf8),
    (228, 0xf701_050c_99db_7c9e, 0x2b06_aeea_6fad_5e03),
    (229, 0x1d52_0fa1_2090_8fb5, 0x7dcc_e716_2a3b_f956),
    (230, 0xaeb5_468a_2c87_ae25, 0xc128_66c8_e35c_9de6),
    (231, 0x4e49_5845_19a0_ed19, 0xc1ce_8d17_45d7_bc82),
    (232, 0x87e3_b7e4_4ff4_4bf2, 0xf55c_9b7e_9ab8_e39b),
    (233, 0x272c_76dd_966f_b9f8, 0x49c8_cb39_2535_2612),
    (234, 0xe18f_5d5b_2f26_ebad, 0x2def_1bca_3e8b_b93d),
    (235, 0xd8e9_9078_22de_ede2, 0x3235_0fe6_7171_d38c),
    (236, 0x1678_db5c_997e_2aaa, 0xa326_e2e5_14d7_cb5b),
    (237, 0xc415_901b_aab1_b194, 0x4269_a15f_c652_cc91),
    (238, 0x1fba_f343_e7a3_8ae7, 0x3ede_9fda_3669_0318),
    (239, 0x76b6_726d_2f88_2897, 0xe346_5aa2_3bc4_5867),
    (240, 0xc68e_4d8d_e930_429c, 0x2633_f216_535a_4902),
    (241, 0x6a64_3f96_daee_6bc1, 0x551d_41a7_3ac9_8cdd),
    (242, 0x3605_635e_dc1d_a861, 0xda85_f160_0ba0_6cdf),
    (243, 0x9adb_8f3d_641a_62f2, 0x3fe2_72aa_da94_4f3d),
    (244, 0xe693_62b6_f824_2827, 0xc4fb_f402_a1f0_814d),
    (245, 0xf091_7920_a2f3_ea05, 0xdd8c_25a6_8112_1d8c),
    (246, 0x6a2b_f873_b683_27ad, 0xbe0e_e70e_c65d_dff8),
    (247, 0x5400_2a31_723b_9bb7, 0xfdc2_6b27_0ef2_b190),
    (248, 0xf42c_2dbd_0f3a_a357, 0x03ac_652e_06b5_3137),
    (249, 0x588a_f10e_520d_2fc4, 0x3349_4792_6b22_02eb),
    (250, 0xc36e_8c40_3215_d8e4, 0x619f_87ec_a66d_63da),
    (251, 0xf023_2337_c38a_cd4b, 0x1a6d_999f_1e87_6828),
    (252, 0x86e3_5605_6e48_c086, 0x78d1_2542_ab8e_7be4),
    (253, 0xcd56_112f_7a5c_bb55, 0x9eb0_34c6_d2bc_e2b5),
    (254, 0xd172_4649_21c8_b83d, 0x3c77_ba8a_5d44_2e30),
    (255, 0x8e5f_1628_75b6_9b1c, 0xab0e_9b79_e348_8246),
    (256, 0x464c_83d3_0403_a067, 0xcb9a_575f_7bee_ea12),
    (257, 0x23bb_6fef_e1fe_251b, 0xfc95_296c_0526_9c17),
    (511, 0xd148_f7a4_99ae_0d25, 0x6820_5f31_ee26_7f7b),
    (512, 0xb022_a57a_d215_005c, 0x0bd9_0e5a_2b15_8c57),
    (513, 0x8639_9c64_af95_b0ed, 0x9b40_2cc0_bd9d_7fc3),
    (4097, 0x275f_1bbf_ad98_393a, 0xf0a9_1011_3a83_a7cc),
];

struct SpyFallbackSource {
    entries: Vec<Vec<u8>>,
    scratch: Vec<u8>,
    decode_calls: usize,
    scratch_growths: usize,
}

impl SpyFallbackSource {
    fn new(entries: Vec<Vec<u8>>) -> Self {
        Self {
            entries,
            scratch: Vec::new(),
            decode_calls: 0,
            scratch_growths: 0,
        }
    }

    fn stage_bytes(&mut self, bytes: &[u8]) {
        let prev_cap = self.scratch.capacity();
        self.scratch.clear();
        self.scratch.extend_from_slice(bytes);
        if self.scratch.capacity() > prev_cap {
            self.scratch_growths += 1;
        }
    }
}

impl FallbackByteSource for SpyFallbackSource {
    fn bytes_equal(&mut self, lhs: u32, rhs: u32) -> DataFusionResult<bool> {
        self.decode_calls += 1;
        let eq = {
            let l = &self.entries[lhs as usize];
            let r = &self.entries[rhs as usize];
            l == r
        };
        let copy = self.entries[lhs as usize].clone();
        self.stage_bytes(&copy);
        Ok(eq)
    }
}

struct NoopSink;

impl BlockSink for NoopSink {
    fn flush_block(&mut self, _part: u32, _records: &[u64], _count: usize) -> DataFusionResult<()> {
        Ok(())
    }
}

#[test]
fn sip128_matches_all_262_vectors() {
    let keys = FingerprintKeys::from_words(0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908);
    let mut buf = vec![0_u8; 4097];
    for (i, b) in buf.iter_mut().enumerate() {
        *b = u8::try_from(i & 0xff).expect("masked to u8");
    }
    assert_eq!(SIP128_REQUIRED_VECTORS.len(), 262);
    for &(len, expected_lo, expected_hi) in &SIP128_REQUIRED_VECTORS {
        let [lo, hi] = keys.fingerprint(&buf[..len]);
        assert_eq!(
            (lo, hi),
            (expected_lo, expected_hi),
            "SipHash-2-4-128 mismatch at len={len}"
        );
    }
}

#[test]
fn identity_uses_both_words_and_null_flags() {
    let mut spy = SpyFallbackSource::new(Vec::new());
    let lo = 0x1122_3344_5566_7788_u64;
    let a = ProbeKey::Fingerprinted {
        fp: [lo, 1],
        is_null: false,
    };
    let b = ProbeKey::Fingerprinted {
        fp: [lo, 2],
        is_null: false,
    };
    let empty = ProbeKey::Fingerprinted {
        fp: fp128_bytes(b""),
        is_null: false,
    };
    let null_k = ProbeKey::Fingerprinted {
        fp: [0, 0],
        is_null: true,
    };
    assert!(!probe_keys_equal(a, b, &mut spy).expect("cmp"));
    assert!(!probe_keys_equal(empty, null_k, &mut spy).expect("cmp"));
    assert!(probe_keys_equal(a, a, &mut spy).expect("cmp"));

    let desc = RecordDesc::try_new(3, 3, &[SlotKind::Count], Some(0), false).expect("desc");
    let mut storage = vec![0_u64; (2 << 20) / 8];
    let mut t1 = T1::try_open(
        &mut storage,
        &desc,
        T1Plan {
            partition_bits: Some(3),
            ..T1Plan::default()
        },
    )
    .expect("open");
    let cap_bits = t1.cap().trailing_zeros();
    let target_home = KeyImage::new(&[lo, 1, 0]).hash().home(cap_bits, 0);
    let mut hi_coll = 2_u64;
    while KeyImage::new(&[lo, hi_coll, 0]).hash().home(cap_bits, 0) != target_home {
        hi_coll += 1;
    }
    let mut sink = NoopSink;
    let ((), allocs) = count_thread_allocations(|| {
        t1.push(&[lo, 1, 0, 1], &mut sink).expect("push a");
        t1.push(&[lo, hi_coll, 0, 1], &mut sink).expect("push b");
        t1.push(&[0, 0, 1, 1], &mut sink).expect("push null");
        t1.push(&[0, 0, 0, 1], &mut sink).expect("push zero_fp");
    });
    assert_eq!(allocs, 0);
    assert_eq!(t1.len(), 4);
}

#[test]
fn fingerprint_probes_do_no_decode_scratch_or_allocation() {
    let mut spy =
        SpyFallbackSource::new(vec![b"alpha-long-key".to_vec(), b"beta-long-key".to_vec()]);
    let k1 = ProbeKey::Fingerprinted {
        fp: fp128_bytes(b"hit"),
        is_null: false,
    };
    let k2 = ProbeKey::Fingerprinted {
        fp: fp128_bytes(b"miss"),
        is_null: false,
    };
    let mut coll_hi = 1_u64;
    while (ProbeKey::Fingerprinted {
        fp: [k1.hash().bits(), coll_hi],
        is_null: false,
    })
    .hash()
    .home(8, 0)
        != k1.hash().home(8, 0)
    {
        coll_hi += 1;
    }
    let k_coll = ProbeKey::Fingerprinted {
        fp: [k1.hash().bits(), coll_hi],
        is_null: false,
    };
    assert_eq!(k_coll.hash().home(8, 0), k1.hash().home(8, 0));

    let ((), fp_allocs) = count_thread_allocations(|| {
        assert!(probe_keys_equal(k1, k1, &mut spy).expect("hit"));
        assert!(!probe_keys_equal(k1, k2, &mut spy).expect("miss"));
        assert!(!probe_keys_equal(k1, k_coll, &mut spy).expect("collision"));
    });
    assert_eq!(
        (spy.decode_calls, spy.scratch_growths, fp_allocs),
        (0, 0, 0)
    );

    let fb1 = ProbeKey::Fallback {
        route_hash: 0xdead_beef,
        byte_id: 0,
        is_null: false,
    };
    let fb2 = ProbeKey::Fallback {
        route_hash: 0xdead_beef,
        byte_id: 1,
        is_null: false,
    };
    let ((), fb_allocs) = count_thread_allocations(|| {
        assert!(!probe_keys_equal(fb1, fb2, &mut spy).expect("fallback diff"));
    });
    assert_eq!(spy.decode_calls, 1);
    assert_eq!(spy.scratch_growths, 1);
    assert!(fb_allocs > 0);
}

#[test]
fn fallback_collision_compares_exact_bytes() {
    let mut spy = SpyFallbackSource::new(vec![
        b"shared-prefix-AAAA".to_vec(),
        b"shared-prefix-BBBB".to_vec(),
        b"shared-prefix-AAAA".to_vec(),
    ]);
    let shared_route = 0x1234_5678_9abc_def0_u64;
    let k0 = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 0,
        is_null: false,
    };
    let k1 = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 1,
        is_null: false,
    };
    let k2 = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 2,
        is_null: false,
    };
    let k_null = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 0,
        is_null: true,
    };

    assert_eq!(k0.hash(), k1.hash());
    assert!(!probe_keys_equal(k0, k1, &mut spy).expect("diff suffix"));
    assert!(probe_keys_equal(k0, k2, &mut spy).expect("equal suffix"));
    assert!(!probe_keys_equal(k0, k_null, &mut spy).expect("null vs non-null"));
    assert_eq!(spy.decode_calls, 2);
}

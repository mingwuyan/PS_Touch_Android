package com.cyberlink.photodirector.jniproxy;

/** 仅声明 PhotoDirector 原版 libUIAthena.so 的 CUIAthena JNI 入口。 */
public class UIAthenaJNI {
    static {
        System.loadLibrary("UIAthena");
    }

    public static final native long new_CUIAthena(String str);
    public static final native void delete_CUIAthena(long j10);
    public static final native boolean CUIAthena_initialize(long j10, Object obj, long j11, Object obj2);
    public static final native boolean CUIAthena_uninitialize(long j10, Object obj);
    public static final native boolean CUIAthena_clear(long j10, Object obj);
    public static final native boolean CUIAthena_beginStroke(long j10, Object obj, int i10, int i11);
    public static final native boolean CUIAthena_addStrokePoint(long j10, Object obj, float f10, float f11);
    public static final native boolean CUIAthena_endStroke(long j10, Object obj);
    public static final native boolean CUIAthena_undo(long j10, Object obj);
    public static final native boolean CUIAthena_clearStrokeHistory(long j10, Object obj);
    public static final native Object CUIAthena_getMask(long j10, Object obj, boolean z10);
}

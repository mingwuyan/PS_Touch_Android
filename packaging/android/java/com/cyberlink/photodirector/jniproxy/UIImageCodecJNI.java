package com.cyberlink.photodirector.jniproxy;

/** 仅声明 PhotoDirector 原版 libUIImageCodec.so 中显著目标分割所需的 ClairObject JNI 入口。 */
public class UIImageCodecJNI {
    static {
        System.loadLibrary("UIImageCodec");
    }

    public static final native long new_ClairObject(String str);
    public static final native void delete_ClairObject(long j10);
    public static final native int ClairObject_InitSalientObjectDetection(long j10, Object obj);
    public static final native int ClairObject_SetSource__SWIG_0(long j10, Object obj, long j11, Object obj2, int i10, int i11, boolean z10);
    public static final native int ClairObject_Apply__SWIG_2(long j10, Object obj, long j11, Object obj2, int i10, int i11, String str);
}

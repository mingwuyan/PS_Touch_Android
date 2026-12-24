package com.cyberlink.photodirector.jniproxy;

/** 仅声明 PhotoDirector 原版 libCommon.so 中智能抠图所需的 CImageBuffer JNI 入口。 */
public class CommonJNI {
    static {
        System.loadLibrary("Common");
    }

    public static final native long new_CImageBuffer__SWIG_0(int i10);
    public static final native long new_CImageBuffer__SWIG_1();
    public static final native void delete_CImageBuffer(long j10);
    public static final native long CImageBuffer_SWIGUpcast(long j10);
    public static final native boolean CImageBuffer_AttachAndroidBitmap(long j10, CImageBuffer cImageBuffer, Object obj);
    public static final native boolean CImageBuffer_DetachAndroidBitmap(long j10, CImageBuffer cImageBuffer);
    public static final native boolean CImageBuffer_CreateBuffer(long j10, CImageBuffer cImageBuffer, long j11, long j12, long j13);
    public static final native boolean CImageBuffer_CopyToAndroidAlphaBitmap(long j10, CImageBuffer cImageBuffer, Object obj);
    public static final native boolean CImageBuffer_CopyToAndroidBitmap(long j10, CImageBuffer cImageBuffer, Object obj);
    public static final native long CImageBuffer_GetWidth(long j10, Object obj);
    public static final native long CImageBuffer_GetHeight(long j10, Object obj);
}

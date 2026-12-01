package app.homemusic.playtest;

import android.Manifest;
import android.app.NativeActivity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;

public class MainActivity extends NativeActivity {
    private static final String TAG = "HomeMusic";

    static {
        // AudioTrack in this libmpv build looks for the helper by name.
        // OpenSL ES, which the player tries first, does not need it.
        try {
            System.loadLibrary("mediakitandroidhelper");
            Log.i(TAG, "helper loaded");
        } catch (UnsatisfiedLinkError error) {
            Log.w(TAG, "helper not loaded", error);
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        Log.i(TAG, "activity start");
        if (Build.VERSION.SDK_INT >= 33
                && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                    != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] {Manifest.permission.POST_NOTIFICATIONS}, 1);
        }
        // android_main runs on a Slint thread, but request the service before the
        // native activity so the process is already a media foreground service
        // by the time playback starts.
        startForegroundService(new Intent(this, PlaybackService.class));
        super.onCreate(savedInstanceState);
    }
}
